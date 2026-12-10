use crate::allocator::RegAllocator;
use crate::ir::*;
use crate::post_edits::*;
use crate::recolor::*;
use crate::reg::*;
use crate::spill_color::*;

mod remat;
mod stress_fuzz;
mod unit;

const FB: u8 = 64; // first float-bank register number

#[derive(Clone, Debug)]
enum TI {
    Const(VReg, u64),
    AddImm(VReg, VReg, u64),
    Op(VReg, VReg, VReg, u8),
    /// dst (early def) = a op b
    OpEarly(VReg, VReg, VReg),
    /// dst (tied to a, conflicts with b) = a op b (2-address non-commutative)
    OpTied(VReg, VReg, VReg),
    Mov(VReg, VReg),
    Out(VReg),
    /// Clobbers caller-saved registers.
    Call,
    /// preg <- vreg
    ToPreg(PReg, VReg),
    /// Uses preg a, defines preg b = f(a); clobbers caller-saved.
    CallP(PReg, PReg),
    FromPreg(VReg, PReg),
    CondBr(VReg),
    Jump,
    Ret,
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn op(a: u64, b: u64, k: u8) -> u64 {
    match k % 4 {
        0 => a.wrapping_add(b),
        1 => a.wrapping_mul(31) ^ b,
        2 => a.wrapping_sub(b).rotate_left(7),
        _ => a ^ b.wrapping_mul(0x9e3779b97f4a7c15),
    }
}

struct Prog {
    f: RaFunc,
    insts: Vec<TI>,
}

fn gen_prog(seed: u64, nregs: usize) -> Prog {
    let mut rng = Rng(seed.wrapping_mul(0x2545F4914F6CDD1D) | 1);
    let mut f = RaFunc::default();
    let mut insts = Vec::new();
    let k = 2 + rng.below(4) as usize; // state values
    let nmain = 2 + rng.below(6) as usize;
    let nglob = rng.below(6) as usize;
    // Layout: main blocks M0..Mn-1, each followed by its two edge blocks;
    // then the exit block. Index of main block i = 3*i, edges 3*i+1, 3*i+2,
    // exit = 3*nmain.
    let exit = 3 * nmain as u32;
    let mut params: Vec<Vec<VReg>> = Vec::new();
    for b in 0..nmain + 1 {
        let n = if b == 0 { 0 } else { k + 1 };
        params.push((0..n).map(|_| f.new_vreg(RegClass::Int)).collect());
    }
    let mut globals = Vec::new();
    let emit = |f: &mut RaFunc, insts: &mut Vec<TI>, t: TI| {
        let s = f.operands.len() as u32;
        let mut flags = 0;
        let mut clob = NO_CLOBBER;
        let caller: PRegSet = (0..nregs - 2).fold(PRegSet::EMPTY, |s, r| s.with(PReg(r as u8)));
        match &t {
            TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
            TI::AddImm(d, a, _) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
            }
            TI::Op(d, a, b, k) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
                // Two-address hints, some commuting: only hints, whatever
                // the operation is.
                flags = match k >> 5 {
                    0..=2 => INST_REUSE_HINT | INST_REUSE_COMMUTES,
                    3 => INST_REUSE_HINT,
                    _ => 0,
                };
            }
            TI::OpEarly(d, a, b) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::EarlyDef));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
            }
            TI::OpTied(d, a, b) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::TiedDef(1)));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::vreg(*b), OperandKind::Use));
            }
            TI::Mov(d, a) => {
                f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                flags = INST_IS_MOVE;
            }
            TI::Out(a) | TI::CondBr(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
            TI::Call => clob = f.add_clobber_set(caller),
            TI::ToPreg(p, v) => {
                f.operands.push(Operand::new(Reg::preg(*p), OperandKind::Def));
                f.operands.push(Operand::new(Reg::vreg(*v), OperandKind::Use));
                flags = INST_IS_MOVE;
            }
            TI::CallP(a, b) => {
                f.operands.push(Operand::new(Reg::preg(*b), OperandKind::Def));
                f.operands.push(Operand::new(Reg::preg(*a), OperandKind::Use));
                f.operands.push(Operand::new(Reg::preg(PReg(1)), OperandKind::Use));
                clob = f.add_clobber_set(caller);
            }
            TI::FromPreg(v, p) => {
                f.operands.push(Operand::new(Reg::vreg(*v), OperandKind::Def));
                f.operands.push(Operand::new(Reg::preg(*p), OperandKind::Use));
                flags = INST_IS_MOVE;
            }
            TI::Jump | TI::Ret => {}
        }
        f.add_inst(s, flags, clob);
        insts.push(t);
    };
    for (b, block_params) in params[..nmain].iter().enumerate() {
        f.begin_block();
        for &p in block_params {
            f.add_param(p);
        }
        let mut avail: Vec<VReg> = globals.clone();
        avail.extend_from_slice(block_params);
        if b == 0 {
            for _ in 0..nglob {
                let v = f.new_vreg(RegClass::Int);
                emit(&mut f, &mut insts, TI::Const(v, rng.next()));
                globals.push(v);
                avail.push(v);
            }
        }
        let fuel = if b == 0 {
            let v = f.new_vreg(RegClass::Int);
            emit(&mut f, &mut insts, TI::Const(v, 3 + rng.below(25)));
            v
        } else {
            block_params[0]
        };
        if avail.is_empty() {
            let v = f.new_vreg(RegClass::Int);
            emit(&mut f, &mut insts, TI::Const(v, rng.next()));
            avail.push(v);
        }
        let nops = rng.below(14);
        for _ in 0..nops {
            let pick = |rng: &mut Rng, avail: &Vec<VReg>| avail[rng.below(avail.len() as u64) as usize];
            match rng.below(12) {
                0 => {
                    let v = f.new_vreg(RegClass::Int);
                    emit(&mut f, &mut insts, TI::Const(v, rng.next()));
                    avail.push(v);
                }
                1 => emit(&mut f, &mut insts, TI::Call),
                2 => {
                    let a = pick(&mut rng, &avail);
                    emit(&mut f, &mut insts, TI::Out(a));
                }
                3 => {
                    let a = pick(&mut rng, &avail);
                    let d = f.new_vreg(RegClass::Int);
                    emit(&mut f, &mut insts, TI::Mov(d, a));
                    avail.push(d);
                }
                4 => {
                    // ABI-style call: args in p0/p1, result in p0.
                    let a = pick(&mut rng, &avail);
                    let b2 = pick(&mut rng, &avail);
                    emit(&mut f, &mut insts, TI::ToPreg(PReg(0), a));
                    emit(&mut f, &mut insts, TI::ToPreg(PReg(1), b2));
                    emit(&mut f, &mut insts, TI::CallP(PReg(0), PReg(0)));
                    let d = f.new_vreg(RegClass::Int);
                    emit(&mut f, &mut insts, TI::FromPreg(d, PReg(0)));
                    avail.push(d);
                }
                5 => {
                    let a = pick(&mut rng, &avail);
                    let b2 = pick(&mut rng, &avail);
                    let d = f.new_vreg(RegClass::Int);
                    emit(&mut f, &mut insts, TI::OpEarly(d, a, b2));
                    avail.push(d);
                }
                6 => {
                    let a = pick(&mut rng, &avail);
                    let d = f.new_vreg(RegClass::Int);
                    emit(&mut f, &mut insts, TI::AddImm(d, a, (rng.next() & 0xff) + 1));
                    avail.push(d);
                }
                7 | 8 => {
                    let a = pick(&mut rng, &avail);
                    let b2 = pick(&mut rng, &avail);
                    let d = f.new_vreg(RegClass::Int);
                    emit(&mut f, &mut insts, TI::OpTied(d, a, b2));
                    avail.push(d);
                }
                _ => {
                    let a = pick(&mut rng, &avail);
                    let b2 = pick(&mut rng, &avail);
                    let d = f.new_vreg(RegClass::Int);
                    emit(&mut f, &mut insts, TI::Op(d, a, b2, rng.next() as u8));
                    avail.push(d);
                }
            }
        }
        // t = fuel - 1 (op 2 with b = const 1 is rotate; use a dedicated encoding)
        let one = f.new_vreg(RegClass::Int);
        emit(&mut f, &mut insts, TI::Const(one, u64::MAX));
        let t = f.new_vreg(RegClass::Int);
        emit(&mut f, &mut insts, TI::Op(t, fuel, one, 0)); // fuel + (-1)
        emit(&mut f, &mut insts, TI::CondBr(t));
        let target = rng.below(nmain as u64 - 1) as usize + 1;
        f.add_succ((3 * b + 1) as u32);
        f.add_succ((3 * b + 2) as u32);
        // Edge blocks: pass [t, k state values].
        for (ei, dest) in [(1, 3 * target as u32), (2, exit)] {
            let _ = ei;
            f.begin_block();
            let mut args = vec![t];
            for _ in 0..k {
                args.push(avail[rng.below(avail.len() as u64) as usize]);
            }
            emit(&mut f, &mut insts, TI::Jump);
            f.add_succ(dest);
            for a in args {
                f.add_arg(a);
            }
        }
    }
    // Exit block.
    f.begin_block();
    for &p in &params[nmain] {
        f.add_param(p);
    }
    for &p in &params[nmain].clone() {
        emit(&mut f, &mut insts, TI::Out(p));
    }
    emit(&mut f, &mut insts, TI::Ret);
    // Constants may be rematerialized instead of spilled.
    if seed % 3 != 0 {
        f.remat.resize(f.vreg_class.len(), false);
        for t in &insts {
            if let TI::Const(d, _) = t {
                f.remat[d.index()] = true;
            }
        }
    }
    // AddImm instructions may be 1-input rematerialized when their base stays live.
    if seed % 2 == 0 {
        f.remat_base.resize(f.vreg_class.len(), VReg(NONE));
        for t in &insts {
            if let TI::AddImm(d, a, _) = t {
                f.remat_base[d.index()] = *a;
            }
        }
    }
    Prog { f, insts }
}

/// Permutes the linear block order (entry stays first): the allocator must
/// not assume blocks are laid out in dominance order.
fn shuffle(p: &Prog, seed: u64) -> Prog {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let nb = p.f.blocks.len();
    let mut perm: Vec<usize> = (0..nb).collect();
    for i in (2..nb).rev() {
        let j = 1 + (rng.next() as usize) % i;
        perm.swap(i, j);
    }
    let mut inv = vec![0u32; nb];
    for (newi, &oldi) in perm.iter().enumerate() {
        inv[oldi] = newi as u32;
    }
    let mut f = RaFunc::default();
    f.vreg_class = p.f.vreg_class.clone();
    f.clobbers = p.f.clobbers.clone();
    f.remat = p.f.remat.clone();
    f.remat_base = p.f.remat_base.clone();
    let mut insts = Vec::new();
    for &ob in &perm {
        let bl = p.f.blocks[ob];
        f.begin_block();
        for &v in p.f.block_params(ob) {
            f.add_param(v);
        }
        for i in bl.inst_start..bl.inst_end {
            let ri = p.f.insts[i as usize];
            let s0 = f.operands.len() as u32;
            f.operands.extend_from_slice(p.f.inst_operands(i as usize));
            f.add_inst(s0, ri.flags, ri.clobber);
            insts.push(p.insts[i as usize].clone());
        }
        for &sb in p.f.block_succs(ob) {
            f.add_succ(inv[sb as usize]);
        }
        for &a in p.f.block_args(ob) {
            f.add_arg(a);
        }
    }
    Prog { f, insts }
}

fn run_ref(p: &Prog) -> Vec<u64> {
    let f = &p.f;
    let mut vals = vec![0u64; f.vreg_class.len()];
    let mut out = Vec::new();
    let mut b = 0usize;
    let mut preg = [0u64; 4];
    let mut steps = 0;
    loop {
        steps += 1;
        assert!(steps < 100_000);
        let bl = f.blocks[b];
        let mut next = None;
        for i in bl.inst_start..bl.inst_end {
            match p.insts[i as usize] {
                TI::Const(d, c) => vals[d.index()] = c,
                TI::AddImm(d, a, k) => vals[d.index()] = vals[a.index()].wrapping_add(k),
                TI::Op(d, a, x, k) => vals[d.index()] = op(vals[a.index()], vals[x.index()], k),
                TI::OpEarly(d, a, x) => vals[d.index()] = op(vals[a.index()], vals[x.index()], 3),
                TI::OpTied(d, a, x) => vals[d.index()] = op(vals[a.index()], vals[x.index()], 2),
                TI::Mov(d, a) => vals[d.index()] = vals[a.index()],
                TI::Out(a) => out.push(vals[a.index()]),
                TI::Call => {}
                TI::ToPreg(r, v) => preg[r.index()] = vals[v.index()],
                TI::CallP(a, r) => preg[r.index()] = preg[a.index()].wrapping_mul(3) ^ preg[1],
                TI::FromPreg(v, r) => vals[v.index()] = preg[r.index()],
                TI::CondBr(a) => {
                    let s = f.block_succs(b);
                    next = Some(if vals[a.index()] != 0 { s[0] } else { s[1] } as usize);
                }
                TI::Jump => next = Some(f.block_succs(b)[0] as usize),
                TI::Ret => return out,
            }
        }
        let nb = next.unwrap();
        let args: Vec<u64> = f.block_args(b).iter().map(|a| vals[a.index()]).collect();
        for (p, v) in f.block_params(nb).iter().zip(args) {
            vals[p.index()] = v;
        }
        b = nb;
    }
}

fn run_alloc(p: &Prog, o: &RaOutput, env: &RegEnv, seed: u64) -> Vec<u64> {
    let f = &p.f;
    let mut rng = Rng(seed | 1);
    let mut regs = [0xdead_beef_u64; 128];
    let mut stack = vec![0xbad_u64; o.num_spill_slots as usize];
    let mut scratch = 0u64;
    let mut out = Vec::new();
    let mut b = 0usize;
    let mut ei = 0usize;
    let caller: Vec<PReg> = env.allocatable[0].iter().copied().filter(|r| !env.callee_saved.contains(*r)).collect();
    let mut steps = 0;
    let consts: std::collections::HashMap<u32, u64> =
        p.insts.iter().filter_map(|t| if let TI::Const(d, c) = t { Some((d.0, *c)) } else { None }).collect();
    let add_imms: std::collections::HashMap<u32, u64> =
        p.insts.iter().filter_map(|t| if let TI::AddImm(d, _, k) = t { Some((d.0, *k)) } else { None }).collect();
    let load = |l: Loc, regs: &[u64; 128], stack: &Vec<u64>, scratch: u64| match l {
        Loc::Reg(r) => regs[r.index()],
        Loc::Stack(s) => stack[s as usize],
        Loc::Scratch => scratch,
        Loc::Remat(v) => consts[&v],
        Loc::RematBase(v, base) => {
            let bv = match base {
                Some(r) => regs[r.index()],
                None => scratch,
            };
            bv.wrapping_add(add_imms[&v])
        }
    };
    loop {
        steps += 1;
        assert!(steps < 100_000);
        let bl = f.blocks[b];
        let mut next = None;
        for i in bl.inst_start..bl.inst_end {
            // Edits at gap i.
            ei = o.edits.partition_point(|e| e.gap < i);
            while ei < o.edits.len() && o.edits[ei].gap == i {
                let e = o.edits[ei];
                let v = load(e.from, &regs, &stack, scratch);
                match e.to {
                    Loc::Reg(r) => regs[r.index()] = v,
                    Loc::Stack(s) => stack[s as usize] = v,
                    Loc::Scratch => scratch = v,
                    Loc::Remat(_) | Loc::RematBase(_, _) => panic!("move into a remat location"),
                }
                ei += 1;
            }
            let ri = f.insts[i as usize];
            let al = |k: usize| o.allocs[ri.op_start as usize + k].index();
            if o.dead_remat_defs.iter().any(|&(_, d)| d == i) {
                continue;
            }
            match p.insts[i as usize] {
                TI::Const(_, c) => regs[al(0)] = c,
                TI::AddImm(_, _, k) => regs[al(0)] = regs[al(1)].wrapping_add(k),
                TI::Op(_, _, _, k) => regs[al(0)] = op(regs[al(1)], regs[al(2)], k),
                TI::OpEarly(..) => {
                    let (a, x) = (regs[al(1)], regs[al(2)]);
                    regs[al(0)] = 0x5555; // early clobber
                    assert!(al(0) != al(1) && al(0) != al(2), "early def shares a register with a use");
                    regs[al(0)] = op(a, x, 3)
                }
                TI::OpTied(_, a_v, x_v) => {
                    if a_v != x_v {
                        assert_ne!(
                            al(0),
                            al(2),
                            "TiedDef(1) shares register with distinct non-tied rhs operand"
                        );
                    }
                    let a = regs[al(1)];
                    if al(0) != al(1) {
                        regs[al(0)] = a;
                    }
                    let x = regs[al(2)];
                    regs[al(0)] = op(regs[al(0)], x, 2);
                }
                TI::Mov(..) | TI::ToPreg(..) | TI::FromPreg(..) => regs[al(0)] = regs[al(1)],
                TI::Out(_) => out.push(regs[al(0)]),
                TI::Call => {
                    for r in &caller {
                        regs[r.index()] = rng.next();
                    }
                }
                TI::CallP(..) => {
                    let v = regs[al(1)].wrapping_mul(3) ^ regs[al(2)];
                    for r in &caller {
                        regs[r.index()] = rng.next();
                    }
                    regs[al(0)] = v;
                }
                TI::CondBr(_) => {
                    let s = f.block_succs(b);
                    next = Some(if regs[al(0)] != 0 { s[0] } else { s[1] } as usize);
                }
                TI::Jump => next = Some(f.block_succs(b)[0] as usize),
                TI::Ret => return out,
            }
        }
        b = next.unwrap();
        let _ = ei;
    }
}

fn env(nregs: usize) -> RegEnv {
    let mut callee = PRegSet::EMPTY;
    callee.insert(PReg(nregs as u8 - 2));
    callee.insert(PReg(nregs as u8 - 1));
    RegEnv {
        has_pair_ldst: true,
        allocatable: [(0..nregs as u8).map(PReg).collect(), vec![PReg(100), PReg(101)]],
        callee_saved: callee,
        partially_saved: PRegSet::EMPTY,
    }
}

/// Number of random programs: `FORGE_RA_SEEDS`, or `default`.
fn seeds(default: u64) -> u64 {
    std::env::var("FORGE_RA_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}


const N: (Option<u8>, &[u8]) = (None, &[]);

type EditTestBlock<'a> = (&'a [(Option<u8>, &'a [u8])], &'a [u32]);

/// A function for the tests of the passes over the allocator's moves:
/// `blocks[b]` lists the instructions of block `b` as (register defined,
/// registers clobbered) and its successors. Returns the function and the
/// operand allocations.
fn edit_func(blocks: &[EditTestBlock<'_>]) -> (RaFunc, Vec<PReg>) {
    let mut f = RaFunc::default();
    let mut allocs = Vec::new();
    for (insts, succs) in blocks {
        f.begin_block();
        for (def, clobbers) in insts.iter() {
            let s = f.operands.len() as u32;
            if let Some(p) = def {
                let v = f.new_vreg(RegClass::Int);
                f.operands.push(Operand::new(Reg::vreg(v), OperandKind::Def));
                allocs.push(PReg(*p));
            }
            let c = if clobbers.is_empty() {
                NO_CLOBBER
            } else {
                let mut set = PRegSet::EMPTY;
                clobbers.iter().for_each(|&r| set.insert(PReg(r)));
                f.add_clobber_set(set)
            };
            f.add_inst(s, 0, c);
        }
        succs.iter().for_each(|&s| f.add_succ(s));
    }
    (f, allocs)
}


struct TBlock {
    params: Vec<VReg>,
    insts: Vec<(TI, u8)>,
    succs: Vec<u32>,
    args: Vec<VReg>,
}

fn blk(params: &[VReg], insts: Vec<(TI, u8)>, succs: &[u32], args: &[VReg]) -> TBlock {
    TBlock { params: params.to_vec(), insts, succs: succs.to_vec(), args: args.to_vec() }
}

/// Vregs `0..n` of a program built by [`build`].
fn vregs(n: u32) -> Vec<VReg> {
    (0..n).map(VReg).collect()
}

/// A program over `nv` integer vregs, for [`env`]`(nregs)`.
fn build(nv: usize, nregs: usize, blocks: Vec<TBlock>) -> Prog {
    let mut f = RaFunc::default();
    for _ in 0..nv {
        f.new_vreg(RegClass::Int);
    }
    let mut insts = Vec::new();
    let caller = (0..nregs as u8 - 2).fold(PRegSet::EMPTY, |s, r| s.with(PReg(r)));
    for b in blocks {
        f.begin_block();
        for p in b.params {
            f.add_param(p);
        }
        for (t, flags) in b.insts {
            let s = f.operands.len() as u32;
            let mut clob = NO_CLOBBER;
            match &t {
                TI::Const(d, _) => f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def)),
                TI::AddImm(d, a, _) => {
                    f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                    f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                }
                TI::Op(d, a, x, _) => {
                    f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                    f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                    f.operands.push(Operand::new(Reg::vreg(*x), OperandKind::Use));
                }
                TI::Mov(d, a) => {
                    f.operands.push(Operand::new(Reg::vreg(*d), OperandKind::Def));
                    f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use));
                }
                TI::Out(a) | TI::CondBr(a) => f.operands.push(Operand::new(Reg::vreg(*a), OperandKind::Use)),
                TI::Call => clob = f.add_clobber_set(caller),
                TI::Jump | TI::Ret => {}
                other => panic!("not supported here: {other:?}"),
            }
            f.add_inst(s, flags, clob);
            insts.push(t);
        }
        for s in b.succs {
            f.add_succ(s);
        }
        for a in b.args {
            f.add_arg(a);
        }
    }
    Prog { f, insts }
}

/// Runs the allocator on `p` and checks the result against the reference
/// interpreter.
fn alloc_checked(p: &Prog, e: &RegEnv) -> RaOutput {
    let mut ra = RegAllocator::new();
    let mut o = RaOutput::default();
    ra.run(&p.f, e, &mut o).unwrap();
    assert_eq!(run_alloc(p, &o, e, 7), run_ref(p), "edits {:?}\n{}", o.edits, ra.dump());
    o
}

/// The moves before the terminator of block `b`, and whether one goes
/// through the scratch location.
fn moves_before_jump(p: &Prog, o: &RaOutput, b: usize) -> (usize, bool) {
    let gap = p.f.blocks[b].inst_end - 1;
    let at: Vec<&Edit> = o.edits.iter().filter(|e| e.gap == gap).collect();
    (at.len(), at.iter().any(|e| e.from == Loc::Scratch || e.to == Loc::Scratch))
}

/// `x, y = y, x op y` around a loop of `n` turns, `x` printed at the end.
///
/// B0: x = 0; y = 1; n; m1 = -1; jump B1(x, y, n)
/// B1(px, py, i): brif i, B2, B3
/// B2: t = px op py; i2 = i + m1; jump B1(py, t, i2)
/// B3: out px; ret
fn swap_loop(op: u8, flags: u8, n: u64, nregs: usize) -> Prog {
    let v = vregs(9);
    let (x, y, k, m1, px, py, i, t, i2) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8]);
    build(9, nregs, vec![
        blk(&[], vec![(TI::Const(x, 0), 0), (TI::Const(y, 1), 0), (TI::Const(k, n), 0), (TI::Const(m1, u64::MAX), 0), (TI::Jump, 0)], &[1], &[x, y, k]),
        blk(&[px, py, i], vec![(TI::CondBr(i), 0)], &[2, 3], &[]),
        blk(&[], vec![(TI::Op(t, px, py, op), flags), (TI::Op(i2, i, m1, 0), 0), (TI::Jump, 0)], &[1], &[py, t, i2]),
        blk(&[], vec![(TI::Out(px), 0), (TI::Ret, 0)], &[], &[]),
    ])
}

