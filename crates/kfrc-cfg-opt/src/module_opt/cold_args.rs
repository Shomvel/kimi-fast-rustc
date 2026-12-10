//! Share the constant setup of repeated terminal cold calls. A thunk takes the
//! remaining arguments in their original order and tail-calls the exact SysV
//! callee. In particular, a per-site track_caller location remains a parameter.
use kfrc_body::fx_hash::HashMap;
use kfrc_body::{PassMode, TypeShape};
use kfrc_cfg_ir::{LirFunction, TargetFeatureSet, alias::AliasDomain, ir::*, verify::VerifyError};

#[derive(Clone, PartialEq, Eq, Hash)]
enum Literal {
    Bits(u128),
    Address(String, i64),
}

fn literal(f: &Function, v: ValueId) -> Option<Literal> {
    let rec = f.inst(v);
    if rec.is_pinned() {
        return None;
    }
    let (id, add) = match rec.op {
        Opcode::Const => match &f.consts[rec.aux as usize] {
            ConstData::Scalar(x) => return Some(Literal::Bits(*x)),
            ConstData::SymbolAddress { symbol, addend } => (*symbol, *addend),
            _ => return None,
        },
        Opcode::SymbolAddr => (SymbolId(rec.aux), 0),
        _ => return None,
    };
    (!f.is_weak_extern_symbol(id)).then(|| Literal::Address(f.symbols[id.index()].clone(), add))
}

#[derive(PartialEq, Eq, Hash)]
struct Key {
    callee: CalleeDecl,
    features: TargetFeatureSet,
    // Type IDs are local to a function. Match the transport (width/sign)
    // separately so identically numbered types from two callers never alias.
    args: Vec<((u8, bool), Option<Literal>)>,
    ret: Option<(u8, bool)>,
}

fn key(f: &Function, v: ValueId) -> Option<Key> {
    let r = f.inst(v);
    if r.op != Opcode::Call {
        return None;
    }
    let decl = &f.callees[r.aux as usize];
    if decl.calling_conv != CallingConv::SysV
        || decl.atomic_kind.is_some()
        || decl.abi.c_variadic
        || decl.symbol.starts_with("__kfrc_")
        || decl.symbol.starts_with("llvm.")

        || !(2..=6).contains(&r.b)
        || decl.abi.args.len() != r.b as usize
    {
        return None;
    }
    let scalar = |mode: PassMode| {
        matches!(mode, PassMode::Direct)
            || matches!(mode,PassMode::DirectScalar(s) if !s.is_float && s.bits<=64)
    };
    let ret = if decl.abi.ret == PassMode::Ignore {
        if !matches!(f.types.shape(f.ty(v)), TypeShape::Unit | TypeShape::Never) {
            return None;
        }
        None
    } else {
        if !scalar(decl.abi.ret) {
            return None;
        }
        let bits = f.scalar_int_info(f.ty(v))?;
        if bits.0 > 64 {
            return None;
        }
        Some(bits)
    };
    let mut args = Vec::new();
    for (&raw, &mode) in f.extra_slice(r.a, r.b).iter().zip(&decl.abi.args) {
        let val = ValueId(raw);
        let info = f.scalar_int_info(f.ty(val))?;
        if info.0 > 64 || !scalar(mode) {
            return None;
        }
        args.push((info, literal(f, val)));
    }
    // Cold error constructors often differ only in the caller location. Keep
    // it on the caller side if the prefix alone already pays for the thunk.
    if args[..args.len() - 1]
        .iter()
        .filter(|a| a.1.is_some())
        .count()
        >= 2
    {
        args.last_mut()?.1 = None;
    }
    if args.iter().filter(|a| a.1.is_some()).count() < 2 {
        return None;
    }
    Some(Key {
        callee: decl.clone(),
        features: f.target_features.clone(),
        args,
        ret,
    })
}


fn helper(src: &Function, call: ValueId, key: &Key, symbol: String) -> Function {
    let rec = src.inst(call);
    let ty = src.ty(call);
    let mut abi = key.callee.abi.clone();
    abi.args = abi
        .args
        .into_iter()
        .zip(&key.args)
        .filter_map(|(mode, arg)| arg.1.is_none().then_some(mode))
        .collect();
    let mut f = Function::new(symbol, abi, ty, src.types.clone());
    f.compile_tier = CompileTier::Tier0Cold;
    f.target_features = src.target_features.clone();
    let b = f.new_block();
    f.blocks[b.index()].is_cold = true;
    let mut args = Vec::new();
    for (&raw, (_, lit)) in src.extra_slice(rec.a, rec.b).iter().zip(&key.args) {
        let argty = src.ty(ValueId(raw));
        let k = match lit {
            None => {
                args.push(f.add_param(argty, ValueFact::Unknown, 0).0);
                continue;
            }
            Some(Literal::Bits(x)) => ConstData::Scalar(*x),
            Some(Literal::Address(s, a)) => ConstData::SymbolAddress {
                symbol: f.intern_symbol(s),
                addend: *a,
            },
        };
        let id = f.add_const(k);
        args.push(
            f.append_inst(
                b,
                InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
                argty,
                ValueFact::Unknown,
            )
            .0,
        );
    }
    let cid = f.add_callee(key.callee.clone());
    let (a, n) = f.push_extra(&args);
    let result = f.append_inst(
        b,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, a, n),
        ty,
        ValueFact::Unknown,
    );
    // Forward the result or fall through to the caller's original trap.
    f.blocks[b.index()].term = Terminator::Return(key.ret.map(|_| result));
    f.recompute_uses();
    f
}

pub fn outline(
    funcs: &mut HashMap<String, LirFunction>,
    order: &[String],
) -> Result<Vec<LirFunction>, VerifyError> {
    let mut groups: HashMap<Key, Vec<(usize, ValueId)>> = HashMap::default();
    for (i, s) in order.iter().enumerate() {
        let Some(f) = funcs.get(s) else { continue };
        for b in f.blocks.iter().skip(1).filter(|b| {
            b.is_cold
                && matches!(
                    b.term,
                    Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable
                )
        }) {
            if let Some(&v) = b.insts.iter().rev().find(|&&v| !f.inst(v).is_dead())
                && let Some(k) = key(f, v)
            {
                groups.entry(k).or_default().push((i, v));
            }
        }
    }
    let mut helpers = Vec::new();
    let mut rewrites: HashMap<usize, Vec<(ValueId, CalleeDecl, u8)>> = HashMap::default();
    let mut profitable: Vec<_> = groups
        .into_iter()
        .filter(|(_, sites)| sites.len() >= 3)
        .collect();
    profitable.sort_unstable_by_key(|(_, sites)| (sites[0].0, sites[0].1.0));
    for (k, sites) in profitable {
        let (from, site) = sites[0];
        let name = format!("{}.kfrc.cold.{}", order[from], site.0);
        if funcs.contains_key(&name) {
            continue;
        }
        let h = helper(&funcs[&order[from]], site, &k, name.clone());
        let decl = CalleeDecl {
            symbol: name,
            abi: h.abi.clone(),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        };
        let mut mask = 0u8;
        for (i, (_, a)) in k.args.iter().enumerate() {
            if a.is_some() {
                mask |= 1 << i;
            }
        }
        helpers.push(LirFunction::try_seal(h)?);
        for (i, v) in sites {
            rewrites.entry(i).or_default().push((v, decl.clone(), mask));
        }
    }
    for (i, changes) in rewrites {
        let sym = &order[i];
        let mut f = funcs.remove(sym).unwrap().into_unsealed();
        let mut removed = Vec::new();
        for (v, decl, mask) in changes {
            let call = f.inst(v);
            let args: Vec<_> = f
                .extra_slice(call.a, call.b)
                .iter()
                .enumerate()
                .filter_map(|(i, &arg)| {
                    if mask & (1 << i) == 0 {
                        Some(arg)
                    } else {
                        removed.push(ValueId(arg));
                        None
                    }
                })
                .collect();
            let (a, b) = f.push_extra(&args);
            let cid = f.add_callee(decl);
            let rec = f.inst_mut(v);
            rec.aux = cid.0;
            rec.a = a;
            rec.b = b;
        }
        f.recompute_uses();
        for v in removed {
            if f.inst(v).uses == 0 {
                f.mark_dead(v);
            }
        }
        funcs.insert(sym.clone(), LirFunction::try_seal(f)?);
    }
    Ok(helpers)
}
