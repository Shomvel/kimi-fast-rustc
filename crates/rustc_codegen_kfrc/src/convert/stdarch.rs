//! Stdarch wrappers that lower to a single operation, whether seen as
//! standalone definitions or within a caller with matching target features.
use super::{Converter, Instance, Operand, Rvalue};
use kfrc_body::Simd128Op;

pub(super) enum Site {
    Definition,
    Call,
}

pub(super) struct StdarchOp {
    pub bits: u16,
    pub op: Simd128Op,
}

impl StdarchOp {
    pub fn rvalue(self, args: Vec<Operand>) -> Rvalue {
        if self.bits == 128 {
            Rvalue::Simd128(self.op, args)
        } else {
            Rvalue::SimdWide {
                bits: self.bits,
                op: self.op,
                args,
            }
        }
    }
}

impl<'tcx> Converter<'tcx> {
    pub(super) fn stdarch_op(
        &self,
        instance: Instance<'tcx>,
        name: &str,
        arity: usize,
        site: Site,
    ) -> Option<StdarchOp> {
        let (bits, suffix) = if let Some(s) = name.strip_prefix("_mm256_") {
            if !self.cfg_supports_simd_wide(256) {
                return None;
            }
            (256, s)
        } else if let Some(s) = name.strip_prefix("_mm512_") {
            // Standalone bodies live under the AVX2 wrapper fast path. Calls
            // only require the caller's AVX-512 feature and the lane-op gate.
            let tf = self.effective_target_features();
            if !tf.has_avx512f()
                || (matches!(site, Site::Definition) && !tf.has_avx2())
                || kfrc_cfg::PassEnv::get().is_disabled("x64_avx512_lane_ops")
            {
                return None;
            }
            (512, s)
        } else {
            (128, name.strip_prefix("_mm_")?)
        };
        let imm = || {
            let c = instance.args.first()?.as_const()?;
            u8::try_from(self.monomorphize(c).try_to_leaf()?.to_bits_unchecked()).ok()
        };
        use Simd128Op::*;
        let op = match (bits, suffix) {
            (128 | 256, "shuffle_epi32") => Pshufd(imm()?),
            (128 | 256, "srli_epi16") => ShrU16Imm(imm()?),
            (128 | 256, "slli_epi16") => Shl16Imm(imm()?),
            (128 | 256, "srli_epi32") => ShrU32Imm(imm()?),
            (128 | 256, "slli_epi32") => Shl32Imm(imm()?),
            (128 | 256, "srli_epi64") => ShrU64Imm(imm()?),
            (128 | 256, "slli_epi64") => Shl64Imm(imm()?),
            (128 | 256, "unpacklo_epi64") => PunpcklQdq,
            (128 | 256, "unpackhi_epi64") => PunpckhQdq,
            (128, "bslli_si128" | "slli_si128") | (256, "bslli_epi128" | "slli_si256") => {
                Pslldq(imm()?)
            }
            (128, "bsrli_si128" | "srli_si128") | (256, "bsrli_epi128" | "srli_si256") => {
                Psrldq(imm()?)
            }
            (256, "set1_epi8") => Splat8,
            (256, "extracti128_si256" | "extractf128_si256") => Extract128(imm()? & 1),
            (256, "inserti128_si256" | "insertf128_si256") => Insert128(imm()? & 1),
            (256, "castsi128_si256" | "zextsi128_si256")
            | (512, "castsi128_si512" | "zextsi128_si512") => ZeroExt128To256,
            (256, "max_epu8") => MaxU8,
            (256, "min_epu8") => MinU8,
            (256, "max_epi8") => MaxS8,
            (256, "min_epi8") => MinS8,
            (256, "permute2x128_si256" | "permute2f128_si256") => Perm2x128(imm()?),
            (256, "alignr_epi8") => Palignr(imm().filter(|&i| i < 16)?),
            (
                512,
                "extracti32x4_epi32" | "extractf32x4_ps" | "extracti64x2_epi64" | "extractf64x2_pd",
            ) => Extract128(imm()? & 3),
            (512, "broadcast_i32x4" | "broadcast_i64x2") => Broadcast128,
            _ => return None,
        };
        (arity == op.arity()).then_some(StdarchOp { bits, op })
    }
}
