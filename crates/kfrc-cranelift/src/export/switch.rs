//! Select sparse search trees and dense jump tables with Cranelift's helper.
use super::*;
use cranelift_frontend::Switch;

impl Exporter<'_, '_> {
    pub(super) fn emit_switch(&mut self, node: NodeId, block: usize) -> Result<(), LowerError> {
        let cases = &self.graph.integer_switches[self.graph.payload(node) as usize];
        let successors = &self.schedule.blocks[block].successors;
        let input = self.graph.input(node, 0);
        let bits = self.scalar_of_node(input)?.bits;
        let value = self.operand(input, bits)?;
        if bits == 128 {
            let default_block = self.blocks[successors[cases.len()]];
            for (idx, (&case, &successor)) in cases.iter().zip(successors).enumerate() {
                let target = self.blocks[successor];
                let next_block = if idx + 1 == cases.len() {
                    default_block
                } else {
                    self.builder.create_block()
                };
                let case_val = self.integer_constant_u128(types::I128, case);
                let matched = self.builder.ins().icmp(IntCC::Equal, value, case_val);
                self.builder
                    .ins()
                    .brif(matched, target, &[], next_block, &[]);
                if idx + 1 != cases.len() {
                    self.builder.switch_to_block(next_block);
                }
            }
            if cases.is_empty() {
                self.builder.ins().jump(default_block, &[]);
            }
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
