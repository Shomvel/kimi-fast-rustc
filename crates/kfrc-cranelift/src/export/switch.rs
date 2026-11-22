//! Select sparse search trees and bounded dense jump tables.
use super::*;
use cranelift_codegen::ir::JumpTableData;
use cranelift_frontend::Switch;

const MIN_TABLE_CASES: usize = 6;
const MAX_TABLE_ENTRIES: u128 = 4096;
const MAX_TABLE_ENTRIES_PER_CASE: usize = 8;

fn table_bounds(cases: &[u128]) -> Option<(u128, usize)> {
    if cases.len() < MIN_TABLE_CASES {
        return None;
    }
    let first = *cases.iter().min()?;
    let last = *cases.iter().max()?;
    let entries = last.checked_sub(first)?.checked_add(1)?;
    (entries != cases.len() as u128
        && entries <= MAX_TABLE_ENTRIES
        && entries <= (cases.len() * MAX_TABLE_ENTRIES_PER_CASE) as u128)
        .then_some((first, entries as usize))
}

impl Exporter<'_, '_> {
    fn emit_dense_switch(
        &mut self,
        value: Value,
        bits: u8,
        cases: &[u128],
        successors: &[usize],
        first: u128,
        entries: usize,
    ) {
        let otherwise = self.blocks[successors[cases.len()]];
        let table_block = self.builder.create_block();
        let index = self
            .builder
            .ins()
            .iadd_imm_s(value, (first as u64 as i64).wrapping_neg());
        let outside =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::UnsignedGreaterThan, index, (entries - 1) as i64);
        self.builder
            .ins()
            .brif(outside, otherwise, &[], table_block, &[]);
        self.builder.switch_to_block(table_block);
        let index = match bits {
            8 | 16 => self.builder.ins().uextend(types::I32, index),
            32 => index,
            64 => self.builder.ins().ireduce(types::I32, index),
            _ => unreachable!(),
        };
        let mut targets = vec![otherwise; entries];
        for (&case, &successor) in cases.iter().zip(successors) {
            targets[(case - first) as usize] = self.blocks[successor];
        }
        let default = self.builder.func.dfg.block_call(otherwise, &[]);
        let targets: Vec<_> = targets
            .into_iter()
            .map(|block| self.builder.func.dfg.block_call(block, &[]))
            .collect();
        let table = self
            .builder
            .create_jump_table(JumpTableData::new(default, &targets));
        self.builder.ins().br_table(index, table);
    }

    pub(super) fn emit_switch(&mut self, node: NodeId, block: usize) -> Result<(), LowerError> {
        let cases = &self.graph.integer_switches[self.graph.payload(node) as usize];
        let successors = &self.schedule.blocks[block].successors;
        let input = self.graph.input(node, 0);
        let bits = self.scalar_of_node(input)?.bits;
        let value = self.operand(input, bits)?;
        if let Some((first, entries)) = table_bounds(cases) {
            self.emit_dense_switch(value, bits, cases, successors, first, entries);
            return Ok(());
        }
        let mut switch = Switch::new();
        for (&case, &successor) in cases.iter().zip(successors) {
            switch.set_entry(case, self.blocks[successor]);
        }
        switch.emit(
            &mut self.builder,
            value,
            self.blocks[successors[cases.len()]],
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_table_bounds_cover_humantime_unit_bytes() {
        let cases = [b'M', b'd', b'h', b'm', b's', b'w', b'y'].map(u128::from);
        assert_eq!(table_bounds(&cases), Some((u128::from(b'M'), 45)));
        assert_eq!(table_bounds(&[10, 11, 12, 13, 14, 15]), None);
    }

    #[test]
    fn dense_table_bounds_reject_small_sparse_and_oversized_switches() {
        assert_eq!(table_bounds(&[0, 1, 2, 3, 4]), None);
        assert_eq!(table_bounds(&[0, 50, 100, 150, 200, 250]), None);
        let at_limit: Vec<_> = (0..512).map(|case| case * 8).collect();
        assert_eq!(table_bounds(&at_limit), Some((0, 4089)));
        let over_limit: Vec<_> = (0..513).map(|case| case * 8).collect();
        assert_eq!(table_bounds(&over_limit), None);
        assert_eq!(table_bounds(&[0, 1, 2, 3, 4, u128::MAX]), None);
    }
}
