use super::*;

#[test]
fn random_programs() {
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    for seed in 1..seeds(5000) {
        let nregs = 4 + (seed % 5) as usize;
        let p = gen_prog(seed, nregs);
        let p = if seed % 2 == 0 { shuffle(&p, seed) } else { p };
        // Exercise both spill strategies independently of block shuffling.
        let mut e = env(nregs);
        e.has_pair_ldst = seed & 2 != 0;
        if let Err(err) = ra.run(&p.f, &e, &mut o) {
            let listing: Vec<String> = p.insts.iter().enumerate().map(|(i, t)| format!("{i}: {t:?}")).collect();
            panic!("seed {seed}: {err}\n{}\nblocks {:?}\n{}", listing.join("\n"), p.f.blocks, ra.dump());
        }
        let want = run_ref(&p);
        let got = run_alloc(&p, &o, &e, seed);
        assert_eq!(want, got, "seed {seed} nregs {nregs}\nprog {:?}\nallocs {:?}\nedits {:?}", p.insts, o.allocs, o.edits);
    }
}

#[test]
fn random_programs_with_cold_blocks() {
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    for seed in 1..seeds(2000) {
        let nregs = 4 + (seed % 5) as usize;
        let p = gen_prog(seed, nregs);
        let mut p = if seed % 2 == 0 { shuffle(&p, seed) } else { p };
        let mut rng = Rng(seed ^ 0x517c_c1b7_2722_0a95);
        p.f.block_cold = (0..p.f.blocks.len()).map(|b| b != 0 && rng.below(4) == 0).collect();
        // Exercise both spill strategies independently of block shuffling.
        let mut e = env(nregs);
        e.has_pair_ldst = seed & 2 != 0;
        if let Err(err) = ra.run(&p.f, &e, &mut o) {
            let listing: Vec<String> = p.insts.iter().enumerate().map(|(i, t)| format!("{i}: {t:?}")).collect();
            panic!("seed {seed}: {err}\n{}\nblocks {:?}\ncold {:?}\n{}", listing.join("\n"), p.f.blocks, p.f.block_cold, ra.dump());
        }
        let want = run_ref(&p);
        let got = run_alloc(&p, &o, &e, seed);
        assert_eq!(want, got, "seed {seed} nregs {nregs}\ncold {:?}\nprog {:?}\nallocs {:?}\nedits {:?}", p.f.block_cold, p.insts, o.allocs, o.edits);
    }
}


// ---------------------------------------------------------------------------
// Vector (128-bit) values sharing the float bank with 64-bit floats.
//
// Machine model: every register and every value is a (lo, hi) pair. A
// `Float` value only defines `lo` (moves and ops of floats leave garbage in
// `hi`); a `Vector` value needs both halves. Calls clobber caller-saved
// registers completely and the *high* half of `partially_saved` registers.
// Spill slots are 8-byte units; a vector slot is two units at an even index.

#[derive(Clone, Debug)]
enum VI {
    Const(VReg, u64),
    Op(VReg, VReg, VReg, u8),
    Mov(VReg, VReg),
    Out(VReg),
    Call,
    /// Vector ABI-style call: argument in preg a, result in preg r.
    CallP(PReg, PReg),
    ToPreg(PReg, VReg),
    FromPreg(VReg, PReg),
    CondBr(VReg),
    Jump,
    Ret,
}

struct VProg {
    f: RaFunc,
    insts: Vec<VI>,
}

fn venv(nf: usize) -> (RegEnv, PRegSet, PRegSet) {
    // ints: p0..p3 (p3 callee-saved); floats: p64.. with the upper half
    // callee-saved, all but the last of those only partially.
    let ints: Vec<PReg> = (0..4).map(PReg).collect();
    let floats: Vec<PReg> = (0..nf as u8).map(|i| PReg(FB + i)).collect();
    let mut callee = PRegSet::EMPTY.with(PReg(3));
    let mut partial = PRegSet::EMPTY;
    for (i, &r) in floats.iter().enumerate() {
        if i >= nf / 2 {
            callee.insert(r);
            if i + 1 < nf {
                partial.insert(r);
            }
        }
    }
    let mut clob = PRegSet::EMPTY;
    for r in ints.iter().chain(&floats) {
        if !callee.contains(*r) {
            clob.insert(*r);
        }
    }
    (RegEnv { has_pair_ldst: true, allocatable: [ints, floats], callee_saved: callee, partially_saved: partial }, clob, partial)
}

fn gen_vec_prog(seed: u64, nf: usize) -> VProg {
    let mut rng = Rng(seed.wrapping_mul(0x2545F4914F6CDD1D) | 1);
    let (_, clob_set, _) = venv(nf);
    let mut f = RaFunc::default();
    let mut insts = Vec::new();
    let k = 2 + rng.below(5) as usize;
    // Block-parameter classes (state values), fixed per program.
    let pclass: Vec<RegClass> =
        (0..k).map(|_| if rng.below(3) == 0 { RegClass::Float } else { RegClass::Vec128 }).collect();
    let nmain = 2 + rng.below(5) as usize;
    let exit = 3 * nmain as u32;
    let mut params: Vec<Vec<VReg>> = Vec::new();
    for b in 0..nmain + 1 {
        let mut ps = Vec::new();
        if b != 0 {
            ps.push(f.new_vreg(RegClass::Int));
            for &c in &pclass {
                ps.push(f.new_vreg(c));
            }
        }
        params.push(ps);
    }
    let a_reg = PReg(FB); // caller-saved float-bank ABI register
    let emit = |f: &mut RaFunc, insts: &mut Vec<VI>, t: VI| {
        let s = f.operands.len() as u32;
        let mut flags = 0;
        let mut clob = NO_CLOBBER;
        let push = |f: &mut RaFunc, r: Reg, k: OperandKind| f.operands.push(Operand::new(r, k));
        match &t {
            VI::Const(d, _) => push(f, Reg::vreg(*d), OperandKind::Def),
            VI::Op(d, a, b, k) => {
                push(f, Reg::vreg(*d), OperandKind::Def);
                push(f, Reg::vreg(*a), OperandKind::Use);
                push(f, Reg::vreg(*b), OperandKind::Use);
                if *k >> 6 == 0 {
                    flags = INST_REUSE_HINT | INST_REUSE_COMMUTES;
                }
            }
            VI::Mov(d, a) => {
                push(f, Reg::vreg(*d), OperandKind::Def);
                push(f, Reg::vreg(*a), OperandKind::Use);
                flags = INST_IS_MOVE;
            }
            VI::Out(a) | VI::CondBr(a) => push(f, Reg::vreg(*a), OperandKind::Use),
            VI::Call => clob = f.add_clobber_set(clob_set),
            VI::CallP(a, r) => {
                push(f, Reg::preg(*r), OperandKind::Def);
                push(f, Reg::preg(*a), OperandKind::Use);
                clob = f.add_clobber_set(clob_set);
            }
            VI::ToPreg(p, v) => {
                push(f, Reg::preg(*p), OperandKind::Def);
                push(f, Reg::vreg(*v), OperandKind::Use);
                flags = INST_IS_MOVE;
            }
            VI::FromPreg(v, p) => {
                push(f, Reg::vreg(*v), OperandKind::Def);
                push(f, Reg::preg(*p), OperandKind::Use);
                flags = INST_IS_MOVE;
            }
            VI::Jump | VI::Ret => {}
        }
        f.add_inst(s, flags, clob);
        insts.push(t);
    };
    let mut globals: Vec<VReg> = Vec::new();
    for b in 0..nmain {
        f.begin_block();
        for &p in &params[b] {
            f.add_param(p);
        }
        let mut avail: Vec<VReg> = globals.clone();
        avail.extend_from_slice(&params[b][params[b].len().min(1)..]);
        let new_val = |f: &mut RaFunc, insts: &mut Vec<VI>, rng: &mut Rng, c: RegClass| {
            let v = f.new_vreg(c);
            emit(f, insts, VI::Const(v, rng.next()));
            v
        };
        if b == 0 {
            for _ in 0..rng.below(8) {
                let c = if rng.below(2) == 0 { RegClass::Float } else { RegClass::Vec128 };
                let v = new_val(&mut f, &mut insts, &mut rng, c);
                globals.push(v);
                avail.push(v);
            }
        }
        let fuel = if b == 0 {
            let v = f.new_vreg(RegClass::Int);
            emit(&mut f, &mut insts, VI::Const(v, 3 + rng.below(25)));
            v
        } else {
            params[b][0]
        };
        for c in [RegClass::Float, RegClass::Vec128] {
            if !avail.iter().any(|v| f.vreg_class[v.index()] == c) {
                let v = new_val(&mut f, &mut insts, &mut rng, c);
                avail.push(v);
            }
        }
        let pick = |rng: &mut Rng, f: &RaFunc, avail: &Vec<VReg>, c: Option<RegClass>| loop {
            let v = avail[rng.below(avail.len() as u64) as usize];
            if c.is_none_or(|c| f.vreg_class[v.index()] == c) {
                return v;
            }
        };
        for _ in 0..rng.below(16) {
            match rng.below(10) {
                0 => {
                    let c = if rng.below(2) == 0 { RegClass::Float } else { RegClass::Vec128 };
                    let v = new_val(&mut f, &mut insts, &mut rng, c);
                    avail.push(v);
                }
                1 => emit(&mut f, &mut insts, VI::Call),
                2 => {
                    let a = pick(&mut rng, &f, &avail, None);
                    emit(&mut f, &mut insts, VI::Out(a));
                }
                3 => {
                    let a = pick(&mut rng, &f, &avail, None);
                    let d = f.new_vreg(f.vreg_class[a.index()]);
                    emit(&mut f, &mut insts, VI::Mov(d, a));
                    avail.push(d);
                }
                4 => {
                    // f(v) for a vector or float v: argument and result in a_reg.
                    let a = pick(&mut rng, &f, &avail, None);
                    let c = f.vreg_class[a.index()];
                    emit(&mut f, &mut insts, VI::ToPreg(a_reg, a));
                    emit(&mut f, &mut insts, VI::CallP(a_reg, a_reg));
                    let d = f.new_vreg(c);
                    emit(&mut f, &mut insts, VI::FromPreg(d, a_reg));
                    avail.push(d);
                }
                _ => {
                    let a = pick(&mut rng, &f, &avail, None);
                    let c = f.vreg_class[a.index()];
                    let b2 = pick(&mut rng, &f, &avail, Some(c));
                    let d = f.new_vreg(c);
                    emit(&mut f, &mut insts, VI::Op(d, a, b2, rng.next() as u8));
                    avail.push(d);
                }
            }
        }
        let one = f.new_vreg(RegClass::Int);
        emit(&mut f, &mut insts, VI::Const(one, u64::MAX));
        let t = f.new_vreg(RegClass::Int);
        emit(&mut f, &mut insts, VI::Op(t, fuel, one, 0));
        emit(&mut f, &mut insts, VI::CondBr(t));
        let target = rng.below(nmain as u64 - 1) as usize + 1;
        f.add_succ((3 * b + 1) as u32);
        f.add_succ((3 * b + 2) as u32);
        for dest in [3 * target as u32, exit] {
            f.begin_block();
            let mut args = vec![t];
            // Often pass a permutation of the block's own parameters
            // (parallel-move cycles), otherwise random values.
            let own = &params[b];
            for (i, &c) in pclass.iter().enumerate() {
                let a = if b > 0 && rng.below(3) != 0 {
                    let j = (i + 1 + rng.below(k as u64) as usize) % k;
                    if pclass[j] == c { own[1 + j] } else { own[1 + i] }
                } else {
                    pick(&mut rng, &f, &avail, Some(c))
                };
                args.push(a);
            }
            emit(&mut f, &mut insts, VI::Jump);
            f.add_succ(dest);
            for a in args {
                f.add_arg(a);
            }
        }
    }
    f.begin_block();
    for &p in &params[nmain] {
        f.add_param(p);
    }
    for &p in &params[nmain].clone()[1..] {
        emit(&mut f, &mut insts, VI::Out(p));
    }
    emit(&mut f, &mut insts, VI::Ret);
    VProg { f, insts }
}

fn vconst(c: RegClass, x: u64) -> (u64, u64) {
    (x, if c == RegClass::Vec128 { x.rotate_left(17) ^ 0x0123_4567_89ab_cdef } else { 0 })
}

fn vcall(x: (u64, u64)) -> (u64, u64) {
    (x.0.wrapping_mul(3) ^ 7, x.1.rotate_left(9) ^ 0x55)
}

fn run_vec_ref(p: &VProg) -> Vec<u64> {
    let f = &p.f;
    let cls = |v: VReg| f.vreg_class[v.index()];
    let mut vals = vec![(0u64, 0u64); f.vreg_class.len()];
    let mut out = Vec::new();
    let mut b = 0usize;
    let mut abi = (0u64, 0u64);
    for _step in 0..100_000 {
        let bl = f.blocks[b];
        let mut next = None;
        for i in bl.inst_start..bl.inst_end {
            match p.insts[i as usize] {
                VI::Const(d, c) => vals[d.index()] = vconst(cls(d), c),
                VI::Op(d, a, x, k) => {
                    let (va, vx) = (vals[a.index()], vals[x.index()]);
                    let hi = if cls(d) == RegClass::Vec128 { op(va.1, vx.1, k) } else { 0 };
                    vals[d.index()] = (op(va.0, vx.0, k), hi);
                }
                VI::Mov(d, a) => vals[d.index()] = vals[a.index()],
                VI::Out(a) => {
                    out.push(vals[a.index()].0);
                    if cls(a) == RegClass::Vec128 {
                        out.push(vals[a.index()].1);
                    }
                }
                VI::Call => {}
                VI::ToPreg(_, v) => abi = vals[v.index()],
                VI::CallP(..) => abi = vcall(abi),
                VI::FromPreg(v, _) => {
                    vals[v.index()] = if cls(v) == RegClass::Vec128 { abi } else { (abi.0, 0) };
                }
                VI::CondBr(a) => {
                    let s = f.block_succs(b);
                    next = Some(if vals[a.index()].0 != 0 { s[0] } else { s[1] } as usize);
                }
                VI::Jump => next = Some(f.block_succs(b)[0] as usize),
                VI::Ret => return out,
            }
        }
        let nb = next.unwrap();
        let args: Vec<(u64, u64)> = f.block_args(b).iter().map(|a| vals[a.index()]).collect();
        for (p, v) in f.block_params(nb).iter().zip(args) {
            vals[p.index()] = v;
        }
        b = nb;
    }
    panic!("reference run did not terminate");
}

fn run_vec_alloc(p: &VProg, o: &RaOutput, nf: usize, seed: u64) -> Vec<u64> {
    let f = &p.f;
    let (_, clob, partial) = venv(nf);
    let cls = |v: VReg| f.vreg_class[v.index()];
    let mut rng = Rng(seed | 1);
    let mut regs = [(0xdead_beef_u64, 0xfeed_u64); 128];
    let mut stack = vec![0xbad_u64; o.num_spill_slots as usize];
    let mut scratch = 0u64;
    let mut out = Vec::new();
    let mut b = 0usize;
    let consts: std::collections::HashMap<u32, u64> =
        p.insts.iter().filter_map(|t| if let VI::Const(d, c) = t { Some((d.0, *c)) } else { None }).collect();
    for _step in 0..100_000 {
        let bl = f.blocks[b];
        let mut next = None;
        for i in bl.inst_start..bl.inst_end {
            let mut ei = o.edits.partition_point(|e| e.gap < i);
            while ei < o.edits.len() && o.edits[ei].gap == i {
                let e = o.edits[ei];
                let wide = e.class == RegClass::Vec128;
                let slot = |s: u32| {
                    assert!(!wide || s % 2 == 0, "vector spill slot {s} not 16-byte aligned");
                    assert!((s + wide as u32) < o.num_spill_slots, "slot {s} out of the spill area");
                    s as usize
                };
                let v = match e.from {
                    Loc::Reg(r) => regs[r.index()],
                    Loc::Stack(s) => (stack[slot(s)], if wide { stack[slot(s) + 1] } else { 0 }),
                    Loc::Scratch => {
                        assert!(!e.class.is_bank1(), "Bank-1 value moved through the GPR scratch");
                        (scratch, 0)
                    }
                    Loc::Remat(v) => (consts[&v], 0),
                    Loc::RematBase(_, _) => panic!("unexpected RematBase in vector test"),
                };
                match e.to {
                    Loc::Reg(r) => regs[r.index()] = if wide { v } else { (v.0, rng.next()) },
                    Loc::Stack(s) => {
                        stack[slot(s)] = v.0;
                        if wide {
                            stack[slot(s) + 1] = v.1;
                        }
                    }
                    Loc::Scratch => {
                        assert!(!e.class.is_bank1(), "Bank-1 value moved through the GPR scratch");
                        scratch = v.0
                    }
                    Loc::Remat(_) | Loc::RematBase(_, _) => panic!("move into a remat location"),
                }
                ei += 1;
            }
            let ri = f.insts[i as usize];
            let al = |k: usize| o.allocs[ri.op_start as usize + k].index();
            let clobber = |regs: &mut [(u64, u64); 128], rng: &mut Rng| {
                for r in clob.iter() {
                    regs[r.index()] = (rng.next(), rng.next());
                }
                for r in partial.iter() {
                    regs[r.index()].1 = rng.next();
                }
            };
            match p.insts[i as usize] {
                VI::Const(d, c) => {
                    let v = vconst(cls(d), c);
                    regs[al(0)] = if cls(d) == RegClass::Vec128 { v } else { (v.0, rng.next()) };
                }
                VI::Op(d, _, _, k) => {
                    let (va, vx) = (regs[al(1)], regs[al(2)]);
                    let hi = if cls(d) == RegClass::Vec128 { op(va.1, vx.1, k) } else { rng.next() };
                    regs[al(0)] = (op(va.0, vx.0, k), hi);
                }
                VI::Mov(d, _) | VI::FromPreg(d, _) => {
                    let v = regs[al(1)];
                    regs[al(0)] = if cls(d) == RegClass::Vec128 { v } else { (v.0, rng.next()) };
                }
                VI::ToPreg(_, a) => {
                    let v = regs[al(1)];
                    regs[al(0)] = if cls(a) == RegClass::Vec128 { v } else { (v.0, rng.next()) };
                }
                VI::Out(a) => {
                    out.push(regs[al(0)].0);
                    if cls(a) == RegClass::Vec128 {
                        out.push(regs[al(0)].1);
                    }
                }
                VI::Call => clobber(&mut regs, &mut rng),
                VI::CallP(..) => {
                    let v = vcall(regs[al(1)]);
                    clobber(&mut regs, &mut rng);
                    regs[al(0)] = v;
                }
                VI::CondBr(_) => {
                    let s = f.block_succs(b);
                    next = Some(if regs[al(0)].0 != 0 { s[0] } else { s[1] } as usize);
                }
                VI::Jump => next = Some(f.block_succs(b)[0] as usize),
                VI::Ret => return out,
            }
        }
        b = next.unwrap();
    }
    panic!("allocated run did not terminate");
}

#[test]
fn random_vector_programs() {
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    let mut vector_cycle_slots = 0;
    for seed in 1..seeds(4000) {
        let nf = 3 + (seed % 6) as usize;
        let p = gen_vec_prog(seed, nf);
        let (e, _, _) = venv(nf);
        if let Err(err) = ra.run(&p.f, &e, &mut o) {
            let listing: Vec<String> = p.insts.iter().enumerate().map(|(i, t)| format!("{i}: {t:?}")).collect();
            panic!("seed {seed}: {err}\n{}\n{}", listing.join("\n"), ra.dump());
        }
        if ra.bank1_scratch_slot.iter().any(|&s| s != NONE) {
            vector_cycle_slots += 1;
        }
        let want = run_vec_ref(&p);
        let got = run_vec_alloc(&p, &o, nf, seed);
        assert_eq!(
            want,
            got,
            "seed {seed} nf {nf}\nprog {:?}\nclasses {:?}\nallocs {:?}\nedits {:?}",
            p.insts,
            p.f.vreg_class,
            o.allocs,
            o.edits
        );
    }
    // The generator must actually exercise 128-bit cycle breaking.
    assert!(vector_cycle_slots > 10, "only {vector_cycle_slots} programs broke a 128-bit cycle");
}


#[test]
fn multi_width_bank1_random_stress_and_cycles() {
    // Full 5-class stress test: Int (1u) + Float (1u) + Vec128 (2u) + Vec256 (4u) + Vec512 (8u),
    // verifying lane-exact semantics, 16B alignment for all vector buckets, zero Loc::Scratch on
    // Bank 1, and zero overlapping/out-of-bounds spill slots across randomized CFGs and calls.
    fn lane_const(c: RegClass, x: u64) -> [u64; 8] {
        let mut out = [0u64; 8];
        let u = c.slot_units() as usize;
        for (i, slot) in out.iter_mut().take(u).enumerate() {
            *slot = x.rotate_left((i as u32) * 11)
                ^ (0x0123_4567_89ab_cdef_u64.wrapping_mul(i as u64 + 1));
        }
        out
    }
    fn lane_op(c: RegClass, a: [u64; 8], b: [u64; 8], k: u8) -> [u64; 8] {
        let mut out = [0u64; 8];
        let u = c.slot_units() as usize;
        for i in 0..u {
            out[i] = op(a[i], b[i], k);
        }
        out
    }

    let bank1_classes = [RegClass::Float, RegClass::Vec128, RegClass::Vec256, RegClass::Vec512];
    for seed in 0..seeds(60) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95);
        let nf = 3 + rng.below(5) as usize; // tight Bank-1 reg counts (3..=7) force heavy spilling & cycles
        let (env, clob_set, partial) = venv(nf);
        let nmain = 2 + rng.below(6) as usize;
        let mut f = RaFunc::default();
        let mut insts: Vec<VI> = Vec::new();
        let emit = |f: &mut RaFunc, insts: &mut Vec<VI>, t: VI| {
            let s = f.operands.len() as u32;
            let mut cl = NO_CLOBBER;
            let mut flags = 0u8;
            match t {
                VI::Const(d, _) => f.operands.push(Operand::new(d.into(), OperandKind::Def)),
                VI::Op(d, a, b, _) => {
                    f.operands.push(Operand::new(d.into(), OperandKind::Def));
                    f.operands.push(Operand::new(a.into(), OperandKind::Use));
                    f.operands.push(Operand::new(b.into(), OperandKind::Use));
                }
                VI::Mov(d, a) => {
                    f.operands.push(Operand::new(d.into(), OperandKind::Def));
                    f.operands.push(Operand::new(a.into(), OperandKind::Use));
                    flags = INST_IS_MOVE;
                }
                VI::Out(a) | VI::CondBr(a) => {
                    f.operands.push(Operand::new(a.into(), OperandKind::Use))
                }
                VI::Call => cl = f.add_clobber_set(clob_set),
                VI::Jump | VI::Ret => {}
                VI::ToPreg(..) | VI::CallP(..) | VI::FromPreg(..) => unreachable!(),
            }
            f.add_inst(s, flags, cl);
            insts.push(t);
        };
        let mut params: Vec<Vec<VReg>> = Vec::new();
        for b in 0..=nmain {
            let mut ps = Vec::new();
            if b > 0 {
                ps.push(f.new_vreg(RegClass::Int));
                for _ in 0..(2 + rng.below(6) as usize) {
                    let c = bank1_classes[rng.below(bank1_classes.len() as u64) as usize];
                    ps.push(f.new_vreg(c));
                }
            }
            params.push(ps);
        }
        for b in 0..=nmain {
            f.begin_block();
            for &p in &params[b] {
                f.add_param(p);
            }
            let mut defs = params[b].clone();
            if b == 0 {
                let cnt = f.new_vreg(RegClass::Int);
                emit(&mut f, &mut insts, VI::Const(cnt, 2 + rng.below(4)));
                defs.push(cnt);
                for &c in &bank1_classes {
                    let v = f.new_vreg(c);
                    emit(&mut f, &mut insts, VI::Const(v, rng.next()));
                    defs.push(v);
                }
            } else {
                for _ in 0..(4 + rng.below(10) as usize) {
                    let r = rng.below(10);
                    if r < 2 {
                        let c = bank1_classes[rng.below(bank1_classes.len() as u64) as usize];
                        let v = f.new_vreg(c);
                        emit(&mut f, &mut insts, VI::Const(v, rng.next()));
                        defs.push(v);
                    } else if r < 3 {
                        emit(&mut f, &mut insts, VI::Call);
                    } else {
                        let c = bank1_classes[rng.below(bank1_classes.len() as u64) as usize];
                        let same: Vec<VReg> =
                            defs.iter().copied().filter(|&v| f.vreg_class[v.index()] == c).collect();
                        if same.is_empty() {
                            let v = f.new_vreg(c);
                            emit(&mut f, &mut insts, VI::Const(v, rng.next()));
                            defs.push(v);
                        } else {
                            let a = same[rng.below(same.len() as u64) as usize];
                            let x = same[rng.below(same.len() as u64) as usize];
                            let d = f.new_vreg(c);
                            let k = rng.below(3) as u8;
                            emit(&mut f, &mut insts, VI::Op(d, a, x, k));
                            defs.push(d);
                        }
                    }
                }
            }
            if b < nmain {
                let mut args = Vec::new();
                for &p in &params[b + 1] {
                    let c = f.vreg_class[p.index()];
                    let same: Vec<VReg> =
                        defs.iter().copied().filter(|&v| f.vreg_class[v.index()] == c).collect();
                    let arg = if same.is_empty() {
                        let v = f.new_vreg(c);
                        emit(&mut f, &mut insts, VI::Const(v, rng.next()));
                        defs.push(v);
                        v
                    } else {
                        same[rng.below(same.len() as u64) as usize]
                    };
                    args.push(arg);
                }
                emit(&mut f, &mut insts, VI::Jump);
                f.add_succ(b as u32 + 1);
                for a in args {
                    f.add_arg(a);
                }
            } else {
                for &v in &defs {
                    if f.vreg_class[v.index()].is_bank1() {
                        emit(&mut f, &mut insts, VI::Out(v));
                    }
                }
                emit(&mut f, &mut insts, VI::Ret);
            }
        }
        let mut ra = RegAllocator::new();
        let mut o = RaOutput::default();
        ra.run(&f, &env, &mut o).expect("multi-width allocation failed");

        // Reference execution
        let cls = |v: VReg| f.vreg_class[v.index()];
        let mut vals = vec![[0u64; 8]; f.vreg_class.len()];
        let mut ref_out = Vec::new();
        let mut b = 0usize;
        loop {
            let bl = f.blocks[b];
            let mut next = None;
            for i in bl.inst_start..bl.inst_end {
                match insts[i as usize] {
                    VI::Const(d, c) => vals[d.index()] = lane_const(cls(d), c),
                    VI::Op(d, a, x, k) => {
                        vals[d.index()] = lane_op(cls(d), vals[a.index()], vals[x.index()], k)
                    }
                    VI::Mov(d, a) => vals[d.index()] = vals[a.index()],
                    VI::Out(a) => {
                        let u = cls(a).slot_units() as usize;
                        ref_out.extend_from_slice(&vals[a.index()][..u]);
                    }
                    VI::Call => {}
                    VI::Jump => next = Some(f.block_succs(b)[0] as usize),
                    VI::Ret => break,
                    _ => unreachable!(),
                }
            }
            let Some(nb) = next else { break };
            let args: Vec<[u64; 8]> = f.block_args(b).iter().map(|a| vals[a.index()]).collect();
            for (p, v) in f.block_params(nb).iter().zip(args) {
                vals[p.index()] = v;
            }
            b = nb;
        }

        // Allocated execution
        let mut regs = [[0xdead_beef_u64; 8]; 128];
        let mut stack = vec![0xbad_u64; o.num_spill_slots as usize];
        let mut scratch = 0u64;
        let mut got_out = Vec::new();
        let mut b = 0usize;
        let mut clob_rng = Rng(seed | 1);
        loop {
            let bl = f.blocks[b];
            let mut next = None;
            for i in bl.inst_start..bl.inst_end {
                let mut ei = o.edits.partition_point(|e| e.gap < i);
                while ei < o.edits.len() && o.edits[ei].gap == i {
                    let e = o.edits[ei];
                    let units = e.class.slot_units();
                    let check_slot = |s: u32| {
                        assert!(
                            units == 1 || s.is_multiple_of(2),
                            "vector slot {s} (units={units}) not 16B aligned"
                        );
                        assert!(
                            s + units <= o.num_spill_slots,
                            "slot {s}+{units} out of spill area {}",
                            o.num_spill_slots
                        );
                        s as usize
                    };
                    let v = match e.from {
                        Loc::Reg(r) => regs[r.index()],
                        Loc::Stack(s) => {
                            let s = check_slot(s);
                            let mut buf = [0u64; 8];
                            buf[..units as usize].copy_from_slice(&stack[s..s + units as usize]);
                            buf
                        }
                        Loc::Scratch => {
                            assert!(
                                !e.class.is_bank1(),
                                "Bank-1 edit must never use GPR Loc::Scratch: {e:?}"
                            );
                            [scratch, 0, 0, 0, 0, 0, 0, 0]
                        }
                        Loc::Remat(_) | Loc::RematBase(_, _) => panic!("unexpected remat in test"),
                    };
                    match e.to {
                        Loc::Reg(r) => {
                            regs[r.index()] = [clob_rng.next(); 8];
                            regs[r.index()][..units as usize]
                                .copy_from_slice(&v[..units as usize]);
                        }
                        Loc::Stack(s) => {
                            let s = check_slot(s);
                            stack[s..s + units as usize].copy_from_slice(&v[..units as usize]);
                        }
                        Loc::Scratch => {
                            assert!(
                                !e.class.is_bank1(),
                                "Bank-1 edit must never write GPR Loc::Scratch: {e:?}"
                            );
                            scratch = v[0];
                        }
                        Loc::Remat(_) | Loc::RematBase(_, _) => panic!("move into remat"),
                    }
                    ei += 1;
                }
                let ri = f.insts[i as usize];
                let al = |k: usize| o.allocs[ri.op_start as usize + k].index();
                match insts[i as usize] {
                    VI::Const(d, c) => regs[al(0)] = lane_const(cls(d), c),
                    VI::Op(d, _, _, k) => {
                        regs[al(0)] = lane_op(cls(d), regs[al(1)], regs[al(2)], k)
                    }
                    VI::Mov(d, _) => {
                        let u = cls(d).slot_units() as usize;
                        let src = regs[al(1)];
                        regs[al(0)][..u].copy_from_slice(&src[..u]);
                    }
                    VI::Out(a) => {
                        let u = cls(a).slot_units() as usize;
                        got_out.extend_from_slice(&regs[al(0)][..u]);
                    }
                    VI::Call => {
                        for r in clob_set.iter() {
                            regs[r.index()] = [clob_rng.next(); 8];
                        }
                        for r in partial.iter() {
                            for lane in 1..8 {
                                regs[r.index()][lane] = clob_rng.next();
                            }
                        }
                    }
                    VI::Jump => next = Some(f.block_succs(b)[0] as usize),
                    VI::Ret => break,
                    _ => unreachable!(),
                }
            }
            let Some(nb) = next else { break };
            b = nb;
        }
        assert_eq!(got_out, ref_out, "multi-width mismatch on seed={seed} nf={nf}");
    }
}

#[test]
fn color_spill_slots_four_bucket_fallback_and_mixed_cycles() {
    // Exercise the >MAX_CELLS (1024) fallback path in `color_spill_slots` with all 4 width buckets
    // (`1u`, `2u`, `4u`, `8u`), verifying zero slot overlap and valid 16B alignment for b >= 1.
    let mut f = RaFunc::default();
    f.begin_block();
    f.add_inst(0, 0, NO_CLOBBER);

    let classes = [RegClass::Int, RegClass::Float, RegClass::Vec128, RegClass::Vec256, RegClass::Vec512];
    let mut out = RaOutput::default();
    let mut cursor = 0u32;
    for i in 0..1040u32 {
        let c = classes[(i as usize) % classes.len()];
        let u = c.slot_units();
        if u > 1 {
            cursor = cursor.next_multiple_of(2);
        }
        out.edits.push(Edit { gap: 0, from: Loc::Reg(PReg(0)), to: Loc::Stack(cursor), class: c });
        cursor += u;
    }
    out.num_spill_slots = cursor;
    color_spill_slots(&f, &[1], &mut out);

    // Every remapped slot must be in bounds, 2-unit aligned for vectors, and occupy disjoint units.
    let mut occupied = vec![false; out.num_spill_slots as usize];
    for e in &out.edits {
        let Loc::Stack(s) = e.to else { panic!("expected stack loc") };
        let u = e.class.slot_units();
        assert!(u == 1 || s.is_multiple_of(2), "fallback slot {s} (u={u}) misaligned");
        assert!(s + u <= out.num_spill_slots);
        for k in s..s + u {
            assert!(!occupied[k as usize], "fallback slot unit {k} overlapped!");
            occupied[k as usize] = true;
        }
    }

    // Simultaneous Bank-1 swap cycles across all 4 Bank-1 width buckets (Float/Vec128/Vec256/Vec512)
    // in a single function using only 2 Bank-1 physical registers (forcing Loc::Scratch -> per-bucket
    // stack scratch slots without triggering color_spill_slots mixed-width collision!).
    let (env, _, _) = venv(2);
    let mut f2 = RaFunc::default();
    let mut all_outs = Vec::new();
    let b1 = [RegClass::Float, RegClass::Vec128, RegClass::Vec256, RegClass::Vec512];
    let mut p_pairs = Vec::new();
    for &c in &b1 {
        let p0 = f2.new_vreg(c);
        let p1 = f2.new_vreg(c);
        p_pairs.push((p0, p1));
    }
    // Block 0 defines initial pairs and jumps to block 1; block 1 swaps each pair back to block 1 or exits.
    f2.begin_block();
    let mut init_args = Vec::new();
    for &(p0, _p1) in &p_pairs {
        let c = f2.vreg_class[p0.index()];
        let a = f2.new_vreg(c);
        let b = f2.new_vreg(c);
        let s = f2.operands.len() as u32;
        f2.operands.push(Operand::new(a.into(), OperandKind::Def));
        f2.add_inst(s, 0, NO_CLOBBER);
        let s = f2.operands.len() as u32;
        f2.operands.push(Operand::new(b.into(), OperandKind::Def));
        f2.add_inst(s, 0, NO_CLOBBER);
        init_args.push(a);
        init_args.push(b);
    }
    let s = f2.operands.len() as u32;
    f2.add_inst(s, 0, NO_CLOBBER); // jump
    f2.add_succ(1);
    for a in init_args {
        f2.add_arg(a);
    }
    // Block 1: header taking all 8 params, swapping each pair on back-edge.
    f2.begin_block();
    for &(p0, p1) in &p_pairs {
        f2.add_param(p0);
        f2.add_param(p1);
        all_outs.push(p0);
        all_outs.push(p1);
    }
    for &v in &all_outs {
        let s = f2.operands.len() as u32;
        f2.operands.push(Operand::new(v.into(), OperandKind::Use));
        f2.add_inst(s, 0, NO_CLOBBER);
    }
    let s = f2.operands.len() as u32;
    f2.add_inst(s, 0, NO_CLOBBER); // condbr to 2 or 3
    f2.add_succ(2);
    f2.add_succ(3);

    // Block 2: back-edge passing swapped pairs!
    f2.begin_block();
    let s = f2.operands.len() as u32;
    f2.add_inst(s, 0, NO_CLOBBER);
    f2.add_succ(1);
    for &(p0, p1) in &p_pairs {
        f2.add_arg(p1);
        f2.add_arg(p0);
    }

    // Block 3: exit
    f2.begin_block();
    let s = f2.operands.len() as u32;
    f2.add_inst(s, 0, NO_CLOBBER);

    let mut ra = RegAllocator::new();
    let mut o2 = RaOutput::default();
    ra.run(&f2, &env, &mut o2).expect("simultaneous 4-bucket Bank-1 cycles must allocate cleanly");
    for e in &o2.edits {
        assert!(!(e.class.is_bank1() && (e.from == Loc::Scratch || e.to == Loc::Scratch)));
    }
}
