use super::*;

/// 3. `switch_lut`: Lower dense constant-producing `Switch` terminators into:
///    - Linear-in-input range folds (`disc + delta`, zero `.rodata`)
///    - 64-bit bitmask membership tests (`((MASK >> (disc - min)) & 1) != 0`, zero `.rodata`)
///    - Compact 1/2/4/8-byte scalar `.rodata` lookup tables
///    - Dual-table `(ptr, len)` `&'static str` / slice `.rodata` lookup tables
pub fn run_switch_lut(func: &mut Function) -> u32 {
    const MIN_CASES: usize = 4;
    const MIN_SYM_CASES: usize = 5;
    const MAX_SPAN: usize = 256;

    #[derive(Clone, PartialEq, Eq)]
    enum ConstArmVal {
        Scalar(u64),
        SliceSym(String, i64, u64),
    }

    enum TargetOutcome {
        Return(ConstArmVal),
        GotoMerge(BlockId, ConstArmVal),
    }

    let resolve_val = |f: &Function, v: ValueId| -> Option<ConstArmVal> {
        if let Some(c) = scalar_const_u64(f, v) {
            return Some(ConstArmVal::Scalar(c));
        }
        if let Some((sym, add, len)) = slice_sym_const(f, v) {
            return Some(ConstArmVal::SliceSym(sym, add, len));
        }
        None
    };

    let resolve_outcome = |f: &Function, mut tgt: JumpTarget| -> Option<TargetOutcome> {
        for _hop in 0..3 {
            let args = f.edge_arg_slice(tgt.args);
            if args.len() == 1 {
                return Some(TargetOutcome::GotoMerge(tgt.block, resolve_val(f, args[0])?));
            }
            if !args.is_empty() {
                return None;
            }
            let blk = &f.blocks[tgt.block.index()];
            for &v in &blk.insts {
                let r = f.inst(v);
                if r.is_dead() {
                    continue;
                }
                if !matches!(
                    r.op,
                    Opcode::Const
                        | Opcode::Copy
                        | Opcode::SymbolAddr
                        | Opcode::MakeSlice
                        | Opcode::Cast
                ) {
                    return None;
                }
            }
            match &blk.term {
                Terminator::Return(Some(rv)) => {
                    return Some(TargetOutcome::Return(resolve_val(f, *rv)?));
                }
                Terminator::Goto(next) => {
                    let nargs = f.edge_arg_slice(next.args);
                    if nargs.len() == 1 {
                        return Some(TargetOutcome::GotoMerge(
                            next.block,
                            resolve_val(f, nargs[0])?,
                        ));
                    }
                    if nargs.is_empty() {
                        tgt = *next;
                        continue;
                    }
                    return None;
                }
                _ => return None,
            }
        }
        None
    };

    let mut lowered = 0u32;
    let n_blocks = func.blocks.len();
    for bi in 0..n_blocks {
        let Terminator::Switch {
            discriminant,
            ref cases,
            otherwise,
        } = func.blocks[bi].term
        else {
            continue;
        };
        let disc_ty = func.ty(discriminant);
        let Some((disc_bits, _)) = func.scalar_int_info(disc_ty) else {
            continue;
        };
        if disc_bits > 64 {
            continue;
        }
        let cases_owned = cases.clone();

        // --- Stage A: Constant-producing Switch (Linear / Scalar LUT / `&str` Slice LUT) ---
        if cases_owned.len() >= MIN_CASES {
            let mut min_k = u64::MAX;
            let mut max_k = 0u64;
            let mut pairs: Vec<(u64, ConstArmVal)> = Vec::with_capacity(cases_owned.len());
            let mut common_merge: Option<Option<BlockId>> = None;
            let mut all_ok = true;
            let mut is_slice_kind: Option<bool> = None;

            for &(k, tgt) in &cases_owned {
                let Some(outcome) = resolve_outcome(func, tgt) else {
                    all_ok = false;
                    break;
                };
                let (kind, val) = match outcome {
                    TargetOutcome::Return(v) => (None, v),
                    TargetOutcome::GotoMerge(m, v) => (Some(m), v),
                };
                let this_slice = matches!(val, ConstArmVal::SliceSym(..));
                if let Some(prev_s) = is_slice_kind {
                    if prev_s != this_slice {
                        all_ok = false;
                        break;
                    }
                } else {
                    is_slice_kind = Some(this_slice);
                }
                if let Some(prev) = common_merge {
                    if prev != kind {
                        all_ok = false;
                        break;
                    }
                } else {
                    common_merge = Some(kind);
                }
                min_k = min_k.min(k);
                max_k = max_k.max(k);
                pairs.push((k, val));
            }

            if all_ok
                && let Some(merge_kind) = common_merge
                && let Some(slice_mode) = is_slice_kind
            {
                let span_u128 = (max_k as u128).saturating_sub(min_k as u128).saturating_add(1);
                let min_req = if slice_mode { MIN_SYM_CASES } else { MIN_CASES };
                if pairs.len() >= min_req
                    && span_u128 <= MAX_SPAN as u128
                    && (span_u128 as usize) <= pairs.len() * 2
                {
                    let span = span_u128 as usize;
                    let mut table_vals: Vec<Option<ConstArmVal>> = vec![None; span];
                    for (k, val) in &pairs {
                        table_vals[(k - min_k) as usize] = Some(val.clone());
                    }
                    let has_holes = table_vals.iter().any(|x| x.is_none());
                    let default_const = if has_holes {
                        match resolve_outcome(func, otherwise) {
                            Some(TargetOutcome::Return(v))
                                if merge_kind.is_none()
                                    && matches!(v, ConstArmVal::SliceSym(..)) == slice_mode =>
                            {
                                Some(v)
                            }
                            Some(TargetOutcome::GotoMerge(m, v))
                                if merge_kind == Some(m)
                                    && matches!(v, ConstArmVal::SliceSym(..)) == slice_mode =>
                            {
                                Some(v)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };

                    if !has_holes || default_const.is_some() {
                        let res_ty_opt = match merge_kind {
                            None => Some(func.return_ty),
                            Some(m) if func.blocks[m.index()].params.len() == 1 => {
                                Some(func.ty(func.blocks[m.index()].params[0]))
                            }
                            _ => None,
                        };
                        if let Some(res_ty) = res_ty_opt {
                            if !slice_mode
                                && let Some((res_bits, _)) = func.scalar_int_info(res_ty)
                                && res_bits <= 64
                            {
                                let u64_ty = intern_u64(func);
                                let bool_ty = intern_bool(func);
                                let bb = BlockId(bi as u32);
                                let resolved_u64: Vec<u64> = table_vals
                                    .iter()
                                    .map(|slot| match slot.as_ref().or(default_const.as_ref()) {
                                        Some(ConstArmVal::Scalar(c)) => *c,
                                        _ => 0,
                                    })
                                    .collect();
                                let res_mask = if res_bits == 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << res_bits) - 1
                                };
                                // Check linear-in-input fold: `resolved_u64[i] == (i + base) & res_mask`
                                let base_val = resolved_u64[0];
                                let is_linear = resolved_u64.iter().enumerate().all(|(i, &v)| {
                                    (v & res_mask) == (base_val.wrapping_add(i as u64) & res_mask)
                                });

                                let disc64 = if disc_bits == 64 {
                                    discriminant
                                } else {
                                    func.append_inst(
                                        bb,
                                        InstRec::new(
                                            Opcode::Cast,
                                            AliasDomain::NONE,
                                            encode_cast(CastKind::IntToInt),
                                            discriminant.0,
                                            0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    )
                                };
                                let idx = if min_k == 0 {
                                    disc64
                                } else {
                                    let c_min = emit_scalar_const(func, bb, min_k, u64_ty);
                                    func.append_inst(
                                        bb,
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Sub),
                                            disc64.0,
                                            c_min.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    )
                                };
                                let c_span = emit_scalar_const(func, bb, span as u64, u64_ty);
                                let in_range = func.append_inst(
                                    bb,
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::Lt),
                                        idx.0,
                                        c_span.0,
                                    ),
                                    bool_ty,
                                    ValueFact::Unknown,
                                );

                                let bb_lut = func.new_block();
                                func.blocks[bb_lut.index()].loop_depth = func.blocks[bi].loop_depth;
                                func.blocks[bi].term = Terminator::Branch {
                                    cond: in_range,
                                    then_target: plain_target(bb_lut),
                                    else_target: otherwise,
                                };

                                let out_val = if is_linear {
                                    // Zero `.rodata` linear fold: `res = cast(idx + base_val)`!
                                    let lin64 = if base_val == 0 {
                                        idx
                                    } else {
                                        let cb = emit_scalar_const(func, bb_lut, base_val, u64_ty);
                                        func.append_inst(
                                            bb_lut,
                                            InstRec::new(
                                                Opcode::BinOp,
                                                AliasDomain::NONE,
                                                encode_binop(BinaryOp::Add),
                                                idx.0,
                                                cb.0,
                                            ),
                                            u64_ty,
                                            ValueFact::Unknown,
                                        )
                                    };
                                    if res_bits == 64 {
                                        lin64
                                    } else {
                                        func.append_inst(
                                            bb_lut,
                                            InstRec::new(
                                                Opcode::Cast,
                                                AliasDomain::NONE,
                                                encode_cast(CastKind::IntToInt),
                                                lin64.0,
                                                0,
                                            ),
                                            res_ty,
                                            ValueFact::Unknown,
                                        )
                                    }
                                } else {
                                    let elem_bytes: u32 = match res_bits {
                                        1..=8 => 1,
                                        9..=16 => 2,
                                        17..=32 => 4,
                                        _ => 8,
                                    };
                                    let mut bytes = Vec::with_capacity(span * elem_bytes as usize);
                                    for &v in &resolved_u64 {
                                        bytes.extend_from_slice(&v.to_le_bytes()[..elem_bytes as usize]);
                                    }
                                    let salt = func.data_objects.len();
                                    let lut_sym = format!(".Lkfrc_lut_{}_{bi}_{salt}_{lowered}", func.symbol);
                                    func.data_objects.push(DataObject {
                                        symbol: lut_sym.clone(),
                                        bytes: bytes.into(),
                                        align: elem_bytes as u64,
                                        writable: false,
                                        thread_local: false,
                                        unnamed_address: true,
                                        binding: DataBinding::Local,
                                        relocations: Vec::new(),
                                    });
                                    let ptr_ty = intern_ptr_u8(func);
                                    let sym_id = func.intern_symbol(&lut_sym);
                                    let base = func.append_inst(
                                        bb_lut,
                                        InstRec::new(
                                            Opcode::SymbolAddr,
                                            AliasDomain::READONLY_CONST,
                                            sym_id.0,
                                            0,
                                            0,
                                        ),
                                        ptr_ty,
                                        ValueFact::NonNull,
                                    );
                                    let elem_ptr = func.append_inst(
                                        bb_lut,
                                        InstRec::new(
                                            Opcode::IndexAddr,
                                            AliasDomain::READONLY_CONST,
                                            elem_bytes,
                                            base.0,
                                            idx.0,
                                        ),
                                        ptr_ty,
                                        ValueFact::NonNull,
                                    );
                                    func.append_inst(
                                        bb_lut,
                                        InstRec::new(
                                            Opcode::Load,
                                            AliasDomain::READONLY_CONST,
                                            0,
                                            elem_ptr.0,
                                            0,
                                        ),
                                        res_ty,
                                        ValueFact::Unknown,
                                    )
                                };
                                func.blocks[bb_lut.index()].term = match merge_kind {
                                    None => Terminator::Return(Some(out_val)),
                                    Some(m) => {
                                        let ea = func.push_edge_args(&[out_val]);
                                        Terminator::Goto(JumpTarget { block: m, args: ea })
                                    }
                                };
                                lowered += 1;
                                continue;
                            } else if slice_mode {
                                // Dual `.rodata` LUT for `&'static str` / `&'static [u8]`!
                                let mut ptr_bytes = vec![0u8; span * 8];
                                let mut ptr_relocs = Vec::with_capacity(span);
                                let mut max_len = 0u64;
                                let mut lens = Vec::with_capacity(span);
                                for (i, slot) in table_vals.iter().enumerate() {
                                    if let Some(ConstArmVal::SliceSym(sym, add, len)) =
                                        slot.as_ref().or(default_const.as_ref())
                                    {
                                        ptr_relocs.push(kfrc_body::DataRelocation {
                                            offset: (i * 8) as u64,
                                            target: sym.clone(),
                                            addend: *add,
                                        });
                                        max_len = max_len.max(*len);
                                        lens.push(*len);
                                    } else {
                                        lens.push(0);
                                    }
                                }
                                let len_bytes: u32 = if max_len <= u8::MAX as u64 {
                                    1
                                } else if max_len <= u32::MAX as u64 {
                                    4
                                } else {
                                    8
                                };
                                let mut len_raw = Vec::with_capacity(span * len_bytes as usize);
                                for &l in &lens {
                                    len_raw.extend_from_slice(&l.to_le_bytes()[..len_bytes as usize]);
                                }
                                let salt = func.data_objects.len();
                                let ptr_sym = format!(".Lkfrc_lut_ptr_{}_{bi}_{salt}_{lowered}", func.symbol);
                                let len_sym = format!(".Lkfrc_lut_len_{}_{bi}_{salt}_{lowered}", func.symbol);
                                func.data_objects.push(DataObject {
                                    symbol: ptr_sym.clone(),
                                    bytes: std::mem::take(&mut ptr_bytes).into(),
                                    align: 8,
                                    writable: false,
                                    thread_local: false,
                                    unnamed_address: true,
                                    binding: DataBinding::Local,
                                    relocations: ptr_relocs,
                                });
                                func.data_objects.push(DataObject {
                                    symbol: len_sym.clone(),
                                    bytes: len_raw.into(),
                                    align: len_bytes as u64,
                                    writable: false,
                                    thread_local: false,
                                    unnamed_address: true,
                                    binding: DataBinding::Local,
                                    relocations: Vec::new(),
                                });

                                let bb = BlockId(bi as u32);
                                let bb_lut = func.new_block();
                                func.blocks[bb_lut.index()].loop_depth = func.blocks[bi].loop_depth;
                                let u64_ty = intern_u64(func);
                                let bool_ty = intern_bool(func);
                                let ptr_ty = intern_ptr_u8(func);
                                let len_elem_ty = match len_bytes {
                                    1 => intern_u8(func),
                                    4 => intern_u32(func),
                                    _ => u64_ty,
                                };

                                let disc64 = if disc_bits == 64 {
                                    discriminant
                                } else {
                                    func.append_inst(
                                        bb,
                                        InstRec::new(
                                            Opcode::Cast,
                                            AliasDomain::NONE,
                                            encode_cast(CastKind::IntToInt),
                                            discriminant.0,
                                            0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    )
                                };
                                let idx = if min_k == 0 {
                                    disc64
                                } else {
                                    let c_min = emit_scalar_const(func, bb, min_k, u64_ty);
                                    func.append_inst(
                                        bb,
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Sub),
                                            disc64.0,
                                            c_min.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    )
                                };
                                let c_span = emit_scalar_const(func, bb, span as u64, u64_ty);
                                let in_range = func.append_inst(
                                    bb,
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::Lt),
                                        idx.0,
                                        c_span.0,
                                    ),
                                    bool_ty,
                                    ValueFact::Unknown,
                                );
                                func.blocks[bi].term = Terminator::Branch {
                                    cond: in_range,
                                    then_target: plain_target(bb_lut),
                                    else_target: otherwise,
                                };

                                let psid = func.intern_symbol(&ptr_sym);
                                let pbase = func.append_inst(
                                    bb_lut,
                                    InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, psid.0, 0, 0),
                                    ptr_ty,
                                    ValueFact::NonNull,
                                );
                                let pptr = func.append_inst(
                                    bb_lut,
                                    InstRec::new(Opcode::IndexAddr, AliasDomain::READONLY_CONST, 8, pbase.0, idx.0),
                                    ptr_ty,
                                    ValueFact::NonNull,
                                );
                                let loaded_ptr = func.append_inst(
                                    bb_lut,
                                    InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 0, pptr.0, 0),
                                    ptr_ty,
                                    ValueFact::NonNull,
                                );

                                let lsid = func.intern_symbol(&len_sym);
                                let lbase = func.append_inst(
                                    bb_lut,
                                    InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, lsid.0, 0, 0),
                                    ptr_ty,
                                    ValueFact::NonNull,
                                );
                                let lptr = func.append_inst(
                                    bb_lut,
                                    InstRec::new(Opcode::IndexAddr, AliasDomain::READONLY_CONST, len_bytes, lbase.0, idx.0),
                                    ptr_ty,
                                    ValueFact::NonNull,
                                );
                                let loaded_len_raw = func.append_inst(
                                    bb_lut,
                                    InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 0, lptr.0, 0),
                                    len_elem_ty,
                                    ValueFact::Unknown,
                                );
                                let loaded_len = if len_bytes == 8 {
                                    loaded_len_raw
                                } else {
                                    func.append_inst(
                                        bb_lut,
                                        InstRec::new(
                                            Opcode::Cast,
                                            AliasDomain::NONE,
                                            encode_cast(CastKind::IntToInt),
                                            loaded_len_raw.0,
                                            0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    )
                                };
                                let slice_v = func.append_inst(
                                    bb_lut,
                                    InstRec::new(Opcode::MakeSlice, AliasDomain::NONE, 0, loaded_ptr.0, loaded_len.0),
                                    res_ty,
                                    ValueFact::Unknown,
                                );
                                func.blocks[bb_lut.index()].term = match merge_kind {
                                    None => Terminator::Return(Some(slice_v)),
                                    Some(m) => {
                                        let ea = func.push_edge_args(&[slice_v]);
                                        Terminator::Goto(JumpTarget { block: m, args: ea })
                                    }
                                };
                                lowered += 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // --- Stage B: 64-bit Bitmask Membership Switch Lowering ---
        // Collapse >= 3 cases jumping to the exact same `(target.block, edge_args)` within a
        // 64-value key window (`max_k - min_k < 64`) into a single `((MASK >> (disc - min)) & 1)` test!
        if cases_owned.len() >= 3 {
            let mut groups: Vec<(JumpTarget, Vec<u64>)> = Vec::new();
            for &(k, tgt) in &cases_owned {
                let tgt_args = func.edge_arg_slice(tgt.args);
                if let Some(g) = groups.iter_mut().find(|(gt, _)| {
                    gt.block == tgt.block && func.edge_arg_slice(gt.args) == tgt_args
                }) {
                    if !g.1.contains(&k) {
                        g.1.push(k);
                    }
                } else {
                    groups.push((tgt, vec![k]));
                }
            }
            // Pick largest group with `len >= 3` and `max_k - min_k < 64`.
            let best_group = groups
                .into_iter()
                .filter(|(_, ks)| {
                    if ks.len() < 3 {
                        return false;
                    }
                    let mn = *ks.iter().min().unwrap();
                    let mx = *ks.iter().max().unwrap();
                    mx.wrapping_sub(mn) < 64
                })
                .max_by_key(|(_, ks)| ks.len());

            if let Some((hit_target, hit_keys)) = best_group {
                let min_k = *hit_keys.iter().min().unwrap();
                let mut mask = 0u64;
                for &k in &hit_keys {
                    mask |= 1u64 << (k - min_k);
                }
                let residual: Vec<(u64, JumpTarget)> = cases_owned
                    .iter()
                    .copied()
                    .filter(|(k, _)| !hit_keys.contains(k))
                    .collect();

                let bb = BlockId(bi as u32);
                let depth = func.blocks[bi].loop_depth;
                let u64_ty = intern_u64(func);
                let bool_ty = intern_bool(func);

                let fallback_target = if residual.is_empty() {
                    otherwise
                } else {
                    let bb_res = func.new_block();
                    func.blocks[bb_res.index()].loop_depth = depth;
                    if residual.len() == 1 {
                        let (rk, rt) = residual[0];
                        let c_rk = emit_scalar_const(func, bb_res, rk, disc_ty);
                        let is_rk = func.append_inst(
                            bb_res,
                            InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::Eq),
                                discriminant.0,
                                c_rk.0,
                            ),
                            bool_ty,
                            ValueFact::Unknown,
                        );
                        func.blocks[bb_res.index()].term = Terminator::Branch {
                            cond: is_rk,
                            then_target: rt,
                            else_target: otherwise,
                        };
                    } else {
                        func.blocks[bb_res.index()].term = Terminator::Switch {
                            discriminant,
                            cases: residual,
                            otherwise,
                        };
                    }
                    plain_target(bb_res)
                };

                let bb_mask = func.new_block();
                func.blocks[bb_mask.index()].loop_depth = depth;

                let disc64 = if disc_bits == 64 {
                    discriminant
                } else {
                    func.append_inst(
                        bb,
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            encode_cast(CastKind::IntToInt),
                            discriminant.0,
                            0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    )
                };
                let idx = if min_k == 0 {
                    disc64
                } else {
                    let c_min = emit_scalar_const(func, bb, min_k, u64_ty);
                    func.append_inst(
                        bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Sub),
                            disc64.0,
                            c_min.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    )
                };
                let c64 = emit_scalar_const(func, bb, 64, u64_ty);
                let in_64 = func.append_inst(
                    bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Lt),
                        idx.0,
                        c64.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                func.blocks[bi].term = Terminator::Branch {
                    cond: in_64,
                    then_target: plain_target(bb_mask),
                    else_target: fallback_target,
                };

                let c_mask = emit_scalar_const(func, bb_mask, mask, u64_ty);
                let shifted = func.append_inst(
                    bb_mask,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Shr),
                        c_mask.0,
                        idx.0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                let c1 = emit_scalar_const(func, bb_mask, 1, u64_ty);
                let bit = func.append_inst(
                    bb_mask,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::BitAnd),
                        shifted.0,
                        c1.0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                let c0 = emit_scalar_const(func, bb_mask, 0, u64_ty);
                let matched = func.append_inst(
                    bb_mask,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Ne),
                        bit.0,
                        c0.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                func.blocks[bb_mask.index()].term = Terminator::Branch {
                    cond: matched,
                    then_target: hit_target,
                    else_target: fallback_target,
                };

                lowered += 1;
            }
        }
    }

    if lowered > 0 {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
    }
    lowered
}



/// Helper: extract a constant `&'static str` / slice `(symbol, addend, len)` from `v`.
fn slice_sym_const(func: &Function, mut v: ValueId) -> Option<(String, i64, u64)> {
    for _ in 0..4 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast if decode_cast(rec.aux) == CastKind::Transmute => v = ValueId(rec.a),
            Opcode::MakeSlice => {
                let (sym, add) = sym_addr_const(func, ValueId(rec.a))?;
                let len = scalar_const_u64(func, ValueId(rec.b))?;
                return Some((sym, add, len));
            }
            _ => return None,
        }
    }
    None
}



/// Helper: extract a static symbol address `(symbol_name, addend)` from `v`.
fn sym_addr_const(func: &Function, mut v: ValueId) -> Option<(String, i64)> {
    for _ in 0..6 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::SymbolAddr => {
                return Some((func.symbols.get(rec.aux as usize)?.clone(), 0));
            }
            Opcode::Const => {
                if let Some(ConstData::SymbolAddress { symbol, addend }) =
                    func.consts.get(rec.aux as usize)
                {
                    return Some((func.symbols.get(symbol.index())?.clone(), *addend));
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}
