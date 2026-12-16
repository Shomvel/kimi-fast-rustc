use super::*;

// A narrow-written slot is loaded in two GPRs to avoid a partial-store
// forwarding stall. If the sole consumer immediately copies it to a
// local, keep both loads before both stores, including for overlap.
fn store_loaded_halves(out: &mut [MInst], src: VReg, mem: MemOp) -> bool {
    let [.., lo, hi] = out else {
        return false;
    };
    let (
        MInst::MovToXmm {
            xmm,
            src: a,
            is_f32: false,
        },
        MInst::MovHiToXmm {
            dst,
            lo: base,
            src: b,
            ..
        },
    ) = (&*lo, &*hi)
    else {
        return false;
    };
    if *dst != XmmOperand::Virt(src) || xmm != base {
        return false;
    }
    let Some(disp) = mem.disp.checked_add(8) else {
        return false;
    };
    let (a, b) = (*a, *b);
    *lo = MInst::Store {
        mem,
        src: a,
        bytes: 8,
    };
    *hi = MInst::Store {
        mem: MemOp { disp, ..mem },
        src: b,
        bytes: 8,
    };
    true
}

impl<'a> IselCtx<'a> {
    pub(super) fn emit_load_exact(&mut self, dst: Reg, mem: MemOp, size: u64, out: &mut Vec<MInst>) {
        match size {
            0 => {
                out.push(MInst::MovImm { dst, imm: 0 });
            }
            1 | 2 | 4 | 8 => {
                out.push(MInst::Load {
                    dst,
                    mem,
                    bytes: size as u8,
                });
            }
            _ => {
                // Decompose non-power-of-two sizes (3, 5, 6, 7) into exact non-overlapping chunks
                // so we never read past the end of the object or pull garbage into high bits.
                let mut offset = 0u64;
                let mut rem = size.min(8);
                let mut first = true;
                while rem > 0 {
                    let chunk = if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let mut m = mem;
                    m.disp = mem.disp.wrapping_add(offset as i32);
                    if first {
                        out.push(MInst::Load {
                            dst,
                            mem: m,
                            bytes: chunk as u8,
                        });
                        first = false;
                    } else {
                        let part = self.alloc_vreg();
                        out.push(MInst::Load {
                            dst: Reg::Virt(part),
                            mem: m,
                            bytes: chunk as u8,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(part),
                            lhs: Reg::Virt(part),
                            imm: (offset * 8) as i32,
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst,
                            lhs: dst,
                            rhs: Reg::Virt(part),
                            is_32: false,
                        });
                    }
                    offset += chunk;
                    rem -= chunk;
                }
            }
        }
    }

    pub(super) fn emit_store_exact(&mut self, mem: MemOp, src: Reg, size: u64, out: &mut Vec<MInst>) {
        match size {
            0 => {}
            1 | 2 | 4 | 8 => {
                out.push(MInst::Store {
                    mem,
                    src,
                    bytes: size as u8,
                });
            }
            _ => {
                // Decompose non-power-of-two sizes (3, 5, 6, 7) into exact non-overlapping stores
                // so we never overwrite neighboring fields or stack bytes.
                let mut offset = 0u64;
                let mut rem = size.min(8);
                while rem > 0 {
                    let chunk = if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let mut m = mem;
                    m.disp = mem.disp.wrapping_add(offset as i32);
                    let chunk_src = if offset == 0 {
                        src
                    } else {
                        let shifted = self.alloc_vreg();
                        out.push(MInst::AluRI {
                            op: AluOp::Shr,
                            dst: Reg::Virt(shifted),
                            lhs: src,
                            imm: (offset * 8) as i32,
                            is_32: false,
                        });
                        Reg::Virt(shifted)
                    };
                    out.push(MInst::Store {
                        mem: m,
                        src: chunk_src,
                        bytes: chunk as u8,
                    });
                    offset += chunk;
                    rem -= chunk;
                }
            }
        }
    }


    pub(super) fn lower_load_inst(&mut self, v: ValueId, rec: kfrc_cfg_ir::ir::InstRec, out: &mut Vec<MInst>) {
                if let Some(&sub) = self.wide_edges.sub_loads.get(&v) {
                    let dst = self.vreg_of(v);
                    let shifted = if sub.shift_bits == 0 {
                        sub.src_reg
                    } else {
                        let t = self.alloc_vreg();
                        out.push(MInst::AluRI {
                            op: AluOp::Shr,
                            dst: Reg::Virt(t),
                            lhs: Reg::Virt(sub.src_reg),
                            imm: i32::from(sub.shift_bits),
                            is_32: false,
                        });
                        t
                    };
                    if sub.signed {
                        out.push(MInst::Movsx {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(shifted),
                            src_bits: sub.bytes * 8,
                        });
                    } else {
                        match sub.bytes {
                            1 => out.push(MInst::AluRI {
                                op: AluOp::And,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(shifted),
                                imm: 0xff,
                                is_32: true,
                            }),
                            2 => out.push(MInst::AluRI {
                                op: AluOp::And,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(shifted),
                                imm: 0xffff,
                                is_32: true,
                            }),
                            4 => out.push(MInst::Mov32 {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(shifted),
                            }),
                            _ => out.push(MInst::Mov {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(shifted),
                            }),
                        }
                    }
                    return;
                }
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let ty = self.func.ty(v);
                if let Some(is_f32) = self.float_bits_of_ty(ty) {
                    let dst = self.vreg_of(v);
                    out.push(MInst::LoadFloat {
                        dst: XmmOperand::Virt(dst),
                        mem,
                        is_f32,
                    });
                    return;
                }
                if let Some(cls) = self.vec_class_of_ty(ty) {
                    let dst_x = self.vreg_of(v);
                    match cls {
                        RegClass::Vec128 => {
                            if !self.ptr_is_narrow_written_slot(ValueId(rec.a)) {
                                out.push(MInst::LoadXmm128 {
                                    xmm: XmmOperand::Virt(dst_x),
                                    mem,
                                });
                            } else {
                                // Avoid STLF stall on narrow-written slots: load two 8B halves into GPR
                                // and pack into Bank-1 `Vec128`.
                                let lo_g = self.alloc_vreg();
                                let hi_g = self.alloc_vreg();
                                out.push(MInst::Load {
                                    dst: Reg::Virt(lo_g),
                                    mem,
                                    bytes: 8,
                                });
                                let mut mem_hi = mem;
                                mem_hi.disp = mem.disp.wrapping_add(8);
                                out.push(MInst::Load {
                                    dst: Reg::Virt(hi_g),
                                    mem: mem_hi,
                                    bytes: 8,
                                });
                                let lo_x = self.alloc_xmm_vreg(RegClass::Vec128);
                                let tmp_x = self.alloc_xmm_vreg(RegClass::Vec128);
                                out.push(MInst::MovToXmm {
                                    xmm: XmmOperand::Virt(lo_x),
                                    src: Reg::Virt(lo_g),
                                    is_f32: false,
                                });
                                out.push(MInst::MovHiToXmm {
                                    dst: XmmOperand::Virt(dst_x),
                                    lo: XmmOperand::Virt(lo_x),
                                    src: Reg::Virt(hi_g),
                                    tmp: XmmOperand::Virt(tmp_x),
                                });
                            }
                        }
                        RegClass::Vec256 => {
                            out.push(MInst::LoadVecWide {
                                reg: XmmOperand::Virt(dst_x),
                                mem,
                                is_512: false,
                            });
                        }
                        RegClass::Vec512 => {
                            out.push(MInst::LoadVecWide {
                                reg: XmmOperand::Virt(dst_x),
                                mem,
                                is_512: true,
                            });
                        }
                        _ => unreachable!(),
                    }
                    return;
                }
                let sa_size = self.func.types.size_align(ty).map_or(8, |sa| sa.size);
                let dst = self.vreg_of(v);
                if sa_size == 0 {
                    self.remat_consts.insert(dst, 0);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dst),
                        imm: 0,
                    });
                } else if sa_size > 8 && sa_size <= 16 {
                    // 2-word load (`&[T]`, `&str`, 16B enum/struct/tuple): load lo @ +0 and hi @ +8!
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes: 8,
                    });
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    self.emit_load_exact(Reg::Virt(hi), mem_hi, sa_size - 8, out);
                    if sa_size == 16 && !rec.is_pinned() {
                        // An ExtractWord may use only one half, even through
                        // copies and bitcasts. Use actual machine operands.
                        self.pair_loads.resize(hi.0 as usize + 1, false);
                        self.pair_loads[dst.0 as usize] = true;
                        self.pair_loads[hi.0 as usize] = true;
                    }
                } else if let Some((bits, signed)) = self.func.scalar_int_info(ty) {
                    let bytes = (bits.div_ceil(8)).clamp(1, 8);
                    if signed && matches!(bits, 8 | 16 | 32) {
                        // Hardware sign-extending memory load (`movsbq`/`movswq`/`movslq`),
                        // replacing 3-inst `Load + Shl + Sar` with 1 compact instruction!
                        out.push(MInst::LoadSx {
                            dst: Reg::Virt(dst),
                            mem,
                            src_bytes: bytes,
                        });
                    } else {
                        out.push(MInst::Load {
                            dst: Reg::Virt(dst),
                            mem,
                            bytes,
                        });
                        if signed && bits < 64 {
                            let shift = (64 - bits) as i32;
                            out.push(MInst::AluRI {
                                op: AluOp::Shl,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(dst),
                                imm: shift,
                                is_32: false,
                            });
                            out.push(MInst::AluRI {
                                op: AluOp::Sar,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(dst),
                                imm: shift,
                                is_32: false,
                            });
                        }
                    }
                } else {
                    self.emit_load_exact(Reg::Virt(dst), mem, sa_size.min(8), out);
                }
    }

    pub(super) fn lower_store_inst(&mut self, rec: kfrc_cfg_ir::ir::InstRec, out: &mut Vec<MInst>) {
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let val_id = ValueId(rec.b);
                let val_ty = self.func.ty(val_id);
                if let Some(is_f32) = self.float_bits_of_ty(val_ty) {
                    let src = self.vreg_of(val_id);
                    out.push(MInst::StoreFloat {
                        src: XmmOperand::Virt(src),
                        mem,
                        is_f32,
                    });
                    return;
                }
                if let Some(cls) = self.vec_class_of_ty(val_ty) {
                    let src_x = self.vreg_of(val_id);
                    if cls == RegClass::Vec128 && self.func.memory_access_alias(rec).is_local() {
                        let load = self.func.inst(val_id);
                        if load.op == Opcode::Load && load.uses == 1 && self.func.memory_access_alias(load).is_local()
                            && !load.is_pinned()
                            && !kfrc_cfg_ir::PassEnv::get().is_disabled("stlf_pair_copy")
                            && store_loaded_halves(out, src_x, mem)
                        {
                            return;
                        }
                    }
                    match cls {
                        RegClass::Vec128 => out.push(MInst::StoreXmm128 {
                            mem,
                            xmm: XmmOperand::Virt(src_x),
                        }),
                        RegClass::Vec256 => out.push(MInst::StoreVecWide {
                            mem,
                            reg: XmmOperand::Virt(src_x),
                            is_512: false,
                        }),
                        RegClass::Vec512 => out.push(MInst::StoreVecWide {
                            mem,
                            reg: XmmOperand::Virt(src_x),
                            is_512: true,
                        }),
                        _ => unreachable!(),
                    }
                    return;
                }
                let sa_size = self.func.types.size_align(val_ty).map_or(8, |sa| sa.size);
                if sa_size == 0 {
                    return;
                }
                if sa_size > 8 && sa_size <= 16 {
                    let lo = self.ensure_gpr_vreg(val_id, out);
                    let hi = self.ensure_gpr_hi_vreg(val_id, out);
                    out.push(MInst::Store {
                        mem,
                        src: Reg::Virt(lo),
                        bytes: 8,
                    });
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    self.emit_store_exact(mem_hi, Reg::Virt(hi), sa_size - 8, out);
                } else if let Some((bits, _)) = self.func.scalar_int_info(val_ty) {
                    let bytes = (bits.div_ceil(8)).clamp(1, 8);
                    if let Some(imm) = self.const_i32(val_id) {
                        out.push(MInst::StoreImm { mem, imm, bytes });
                    } else {
                        let val = self.ensure_gpr_vreg(val_id, out);
                        out.push(MInst::Store {
                            mem,
                            src: Reg::Virt(val),
                            bytes,
                        });
                    }
                } else {
                    let sz = sa_size.min(8);
                    if matches!(sz, 1 | 2 | 4 | 8)
                        && let Some(imm) = self.const_i32(val_id)
                    {
                        out.push(MInst::StoreImm {
                            mem,
                            imm,
                            bytes: sz as u8,
                        });
                    } else {
                        let val = self.ensure_gpr_vreg(val_id, out);
                        self.emit_store_exact(mem, Reg::Virt(val), sz, out);
                    }
                }
    }

    pub(super) fn lower_copy_bytes(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        if let Some(&wc) = self.wide_edges.copies.get(&v) {
            let r = self.func.inst(v);
            let dst = ValueId(self.func.extra_slice(r.a, r.b)[0]);
            for k in 0..wc.num_words {
                let mem = self.select_mem_op(dst, (k * 8) as i32);
                let src_reg = self.wide_edges.calls[&wc.call][wc.start_word + k];
                out.push(MInst::Store {
                    mem,
                    src: Reg::Virt(src_reg),
                    bytes: 8,
                });
            }
            return;
        }
        let rec = self.func.inst(v);
        let slice = self.func.extra_slice(rec.a, rec.b);
        if slice.len() < 3 {
            return;
        }
        let dst_id = ValueId(slice[0]);
        let src_id = ValueId(slice[1]);
        let cnt_id = ValueId(slice[2]);
        let elem_sz = rec.aux as u64;
        if elem_sz == 0 {
            return;
        }
        let dst = self.vreg_of(dst_id);
        let src = self.vreg_of(src_id);
        if let Some(cnt_c) = self.const_i32(cnt_id)
            && cnt_c >= 0
            && let Some(total) = (cnt_c as u64).checked_mul(elem_sz)
        {
            if total == 0 {
                return;
            }
            if kfrc_cfg_ir::target_features::inline_fixed_copy_for_features(
                total,
                self.cur_block_is_cold,
                &self.func.target_features,
            ) {
                let has_simd = self.has_simd;
                let allows_avx2 = self
                    .func
                    .target_features
                    .has(kfrc_cfg_ir::TargetFeatureSet::AVX2);
                let allows_avx512f = self
                    .func
                    .target_features
                    .has(kfrc_cfg_ir::TargetFeatureSet::AVX512F);
                if has_simd && total == 64 && allows_avx512f {
                    let tmp_x = self.alloc_xmm_vreg(RegClass::Vec512);
                    out.push(MInst::LoadVecWide {
                        reg: XmmOperand::Virt(tmp_x),
                        mem: self.select_mem_op(src_id, 0),
                        is_512: true,
                    });
                    out.push(MInst::StoreVecWide {
                        mem: self.select_mem_op(dst_id, 0),
                        reg: XmmOperand::Virt(tmp_x),
                        is_512: true,
                    });
                    return;
                }
                if has_simd && total == 32 && (allows_avx2 || allows_avx512f) {
                    let tmp_x = self.alloc_xmm_vreg(RegClass::Vec256);
                    out.push(MInst::LoadVecWide {
                        reg: XmmOperand::Virt(tmp_x),
                        mem: self.select_mem_op(src_id, 0),
                        is_512: false,
                    });
                    out.push(MInst::StoreVecWide {
                        mem: self.select_mem_op(dst_id, 0),
                        reg: XmmOperand::Virt(tmp_x),
                        is_512: false,
                    });
                    return;
                }
                // Expand small fixed-size copies locally (covers `Vec`, `String`,
                // `&[T]`, `Result`, `__m256i`, `__m512i` without `call memcpy@plt` overhead and
                // caller-saved register clobbering!). Use 16B XMM `movdqu` for `>= 48B` or
                // non-slot `>= 32B` copies, and 8B GPR for `<= 32B` slot copies (zero STLF).
                let mut off = 0u64;
                let mut rem = total;
                let is_slot_copy = matches!(
                    self.func.inst(src_id).op,
                    Opcode::SlotAddr | Opcode::FieldAddr
                ) || matches!(
                    self.func.inst(dst_id).op,
                    Opcode::SlotAddr | Opcode::FieldAddr
                );
                let src_narrow_written = !kfrc_cfg_ir::PassEnv::get().is_disabled("stlf_copy_guard")
                    && self.ptr_is_narrow_written_slot(src_id);
                let allow_rodata_xmm = !kfrc_cfg_ir::PassEnv::get().is_disabled("rodata_copy_xmm");
                let src_rodata = allow_rodata_xmm && self.rodata_src_key(src_id, 0).is_some();
                let allow_wide_copy = !kfrc_cfg_ir::PassEnv::get().is_disabled("inline_fixed_copy_wide");
                if !src_narrow_written
                    && (total >= 48
                        || (total >= 32 && (!is_slot_copy || src_rodata))
                        || (total >= 16 && src_rodata))
                {
                    if allow_wide_copy && allows_avx512f && !src_rodata {
                        while rem >= 64 {
                            let tmp_z = self.alloc_xmm_vreg(RegClass::Vec512);
                            out.push(MInst::LoadVecWide {
                                reg: XmmOperand::Virt(tmp_z),
                                mem: self.select_mem_op(src_id, off as i32),
                                is_512: true,
                            });
                            out.push(MInst::StoreVecWide {
                                mem: self.select_mem_op(dst_id, off as i32),
                                reg: XmmOperand::Virt(tmp_z),
                                is_512: true,
                            });
                            off += 64;
                            rem -= 64;
                        }
                    }
                    if allow_wide_copy && (allows_avx2 || allows_avx512f) && !src_rodata {
                        while rem >= 32 {
                            let tmp_y = self.alloc_xmm_vreg(RegClass::Vec256);
                            out.push(MInst::LoadVecWide {
                                reg: XmmOperand::Virt(tmp_y),
                                mem: self.select_mem_op(src_id, off as i32),
                                is_512: false,
                            });
                            out.push(MInst::StoreVecWide {
                                mem: self.select_mem_op(dst_id, off as i32),
                                reg: XmmOperand::Virt(tmp_y),
                                is_512: false,
                            });
                            off += 32;
                            rem -= 32;
                        }
                    }
                    while rem >= 16 {
                        let tmp_x = if let Some(key) = allow_rodata_xmm
                            .then(|| self.rodata_src_key(src_id, off as i64))
                            .flatten()
                        {
                            if let Some(&cached) = self.rodata_xmm_cache.get(&key) {
                                cached
                            } else {
                                let x = self.alloc_xmm_vreg(RegClass::Vec128);
                                out.push(MInst::LoadXmm128 {
                                    xmm: XmmOperand::Virt(x),
                                    mem: self.select_mem_op(src_id, off as i32),
                                });
                                self.rodata_xmm_cache.insert(key, x);
                                x
                            }
                        } else {
                            let x = self.alloc_xmm_vreg(RegClass::Vec128);
                            out.push(MInst::LoadXmm128 {
                                xmm: XmmOperand::Virt(x),
                                mem: self.select_mem_op(src_id, off as i32),
                            });
                            x
                        };
                        out.push(MInst::StoreXmm128 {
                            mem: self.select_mem_op(dst_id, off as i32),
                            xmm: XmmOperand::Virt(tmp_x),
                        });
                        off += 16;
                        rem -= 16;
                    }
                }
                while rem > 0 {
                    let chunk = if rem >= 8 {
                        8
                    } else if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let tmp = self.alloc_vreg();
                    out.push(MInst::Load {
                        dst: Reg::Virt(tmp),
                        mem: self.select_mem_op(src_id, off as i32),
                        bytes: chunk,
                    });
                    out.push(MInst::Store {
                        mem: self.select_mem_op(dst_id, off as i32),
                        src: Reg::Virt(tmp),
                        bytes: chunk,
                    });
                    off += u64::from(chunk);
                    rem -= u64::from(chunk);
                }
                return;
            }
        }
        let cnt = self.vreg_of(cnt_id);
        let total_v = if elem_sz == 1 {
            cnt
        } else {
            let tv = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Imul,
                dst: Reg::Virt(tv),
                lhs: Reg::Virt(cnt),
                imm: elem_sz as i32,
                is_32: false,
            });
            tv
        };
        self.has_calls = true;
        out.push(MInst::CallDirect {
            symbol: "memcpy".to_owned(),
            args: vec![Reg::Virt(dst), Reg::Virt(src), Reg::Virt(total_v)],
            stack_args: Vec::new(),
            ret: None,
            ret2: None,
            xmm_args: Vec::new(),
            xmm_rets: Vec::new(),
            has_wide_vec_arg: false,
            varargs_al: None,
            preserve_most: false,
            extra_rets: Vec::new(),
        });
    }

    /// If `ptr` derives via constant offsets from an immutable `READONLY_CONST` symbol address,
    /// return `(symbol_id, total_byte_offset)` so `CopyBytes` can use 16B XMM loads AND reuse
    /// already-loaded XMM registers across repeated `.rodata` copies in the same block.
    fn rodata_src_key(
        &self,
        mut ptr: ValueId,
        extra_off: i64,
    ) -> Option<(kfrc_cfg_ir::ir::SymbolId, i64)> {
        let mut off = extra_off;
        for _ in 0..8 {
            let r = self.func.inst(ptr);
            match r.op {
                Opcode::Const if r.alias == kfrc_cfg_ir::alias::AliasDomain::READONLY_CONST => {
                    if let ConstData::SymbolAddress { symbol, addend } =
                        self.func.consts[r.aux as usize]
                    {
                        return off.checked_add(addend).map(|total| (symbol, total));
                    }
                    return None;
                }
                Opcode::SymbolAddr
                    if r.alias == kfrc_cfg_ir::alias::AliasDomain::READONLY_CONST =>
                {
                    return Some((kfrc_cfg_ir::ir::SymbolId(r.aux), off));
                }
                Opcode::Copy => ptr = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    ptr = ValueId(r.a);
                }
                Opcode::FieldAddr => {
                    off = off.checked_add(i64::from(r.aux))?;
                    ptr = ValueId(r.a);
                }
                Opcode::IndexAddr => {
                    let idx = self.const_i32(ValueId(r.b))?;
                    let delta = i64::from(idx).checked_mul(i64::from(r.aux))?;
                    off = off.checked_add(delta)?;
                    ptr = ValueId(r.a);
                }
                _ => return None,
            }
        }
        None
    }
}
