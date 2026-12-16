use super::*;

impl BlockLowerCtx<'_> {
    // A checked i128 result needs three words. CheckedBinOp represents a
    // two-word pair, so materialize each field at its recorded byte offset.
    pub(super) fn store_wide_checked(
        &mut self,
        dst: Place,
        op: BinaryOp,
        a: ValueId,
        b: ValueId,
        signed: bool,
    ) -> Result<(), BuildError> {
        use BinaryOp::*;
        let tuple = self.place_ty(dst);
        let [Some(value), Some(flag)] = [0, 1].map(|i| self.func.types.field(tuple, None, i))
        else {
            return Err(BuildError::new("missing wide checked result layout"));
        };
        let ty = value.ty;
        let result = self.emit_binop(op, a, b, ty);
        let overflow = match op {
            Add if !signed => self.emit_binop(Lt, result, a, flag.ty),
            Sub if !signed => self.emit_binop(Lt, a, b, flag.ty),
            Add | Sub => {
                // Addition overflows if the result differs in sign from both
                // operands. For subtraction, compare both signs to the minuend.
                let x = self.emit_binop(BitXor, result, a, ty);
                let y = self.emit_binop(BitXor, if op == Sub { a } else { result }, b, ty);
                let bits = self.emit_binop(BitAnd, x, y, ty);
                let zero = self.func.emit_scalar(self.bb, 0, ty);
                self.emit_binop(Lt, bits, zero, flag.ty)
            }
            Mul => {
                let high = self.mul_high_128(a, b, ty);
                let extension = if signed {
                    let shift = self.func.emit_scalar(self.bb, 127, self.usize_ty);
                    self.emit_binop(Shr, result, shift, ty)
                } else {
                    self.func.emit_scalar(self.bb, 0, ty)
                };
                self.emit_binop(Ne, high, extension, flag.ty)
            }
            _ => unreachable!(),
        };
        let (base, alias) = self.place_address(dst)?;
        for (field, v) in [(value, result), (flag, overflow)] {
            let addr = self.field_addr(base, alias, field.offset, field.ty);
            self.func
                .emit_store(self.bb, alias, addr, 0, v, self.unit_ty);
        }
        Ok(())
    }

    // In radix 2^64 the low digits are unsigned, while the high digits
    // inherit the operands' signedness. Accumulate cross terms separately
    // so each product plus carry fits in 128 bits.
    fn mul_high_128(&mut self, a: ValueId, b: ValueId, ty: TyId) -> ValueId {
        use BinaryOp::*;
        let mask = self.func.emit_scalar(self.bb, u64::MAX.into(), ty);
        let shift = self.func.emit_scalar(self.bb, 64, self.usize_ty);
        let mut bin = |op, l, r| self.emit_binop(op, l, r, ty);
        let a0 = bin(BitAnd, a, mask);
        let a1 = bin(Shr, a, shift);
        let b0 = bin(BitAnd, b, mask);
        let b1 = bin(Shr, b, shift);
        let low = bin(Mul, a0, b0);
        let carry = bin(Shr, low, shift);
        // The low product is unsigned even for signed inputs.
        let carry = bin(BitAnd, carry, mask);
        let t = bin(Mul, a1, b0);
        let t = bin(Add, t, carry);
        let t0 = bin(BitAnd, t, mask);
        let t1 = bin(Shr, t, shift);
        let u = bin(Mul, a0, b1);
        let u = bin(Add, u, t0);
        let u1 = bin(Shr, u, shift);
        let high = bin(Mul, a1, b1);
        let high = bin(Add, high, t1);
        bin(Add, high, u1)
    }
}
