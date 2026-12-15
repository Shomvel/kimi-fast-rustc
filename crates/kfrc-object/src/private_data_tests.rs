use super::*;
use kfrc_body::{CodeRelocation, DataRelocation};
use object::{Object as _, ObjectSection as _, ObjectSymbol as _, RelocationTarget};

#[test]
fn private_constant_graph_preserves_section_targets_and_addends() {
    let bytes = DataObject {
        symbol: ".Lkfrc_const_payload".into(),
        bytes: b"abcdEFGH".to_vec().into(),
        align: 4,
        unnamed_address: true,
        ..Default::default()
    };
    let alias = DataObject {
        symbol: ".Lkfrc_const_alias".into(),
        align: 32,
        ..bytes.clone()
    };
    let parent = DataObject {
        symbol: ".Lkfrc_const_parent".into(),
        bytes: vec![0; 8].into(),
        align: 8,
        relocations: vec![DataRelocation {
            offset: 0,
            target: alias.symbol.clone(),
            addend: 3,
        }],
        ..bytes.clone()
    };
    let named = DataObject {
        symbol: ".Lkfrc_named".into(),
        unnamed_address: false,
        ..bytes.clone()
    };
    let shared = DataObject {
        symbol: ".Lkfrc_const_promoted".into(),
        binding: DataBinding::Global { hidden: true },
        ..bytes.clone()
    };
    let f = ObjectFunction {
        function: EncodedFunction {
            symbol: "caller".into(),
            bytes: vec![0x48, 0x8d, 0x05, 0, 0, 0, 0, 0xc3],
            align: 1,
            relocations: vec![CodeRelocation {
                offset: 3,
                target: parent.symbol.clone(),
                kind: CodeRelocationKind::PcRelative,
                addend: -4,
            }],
            section_tier: CodeSectionTier::Normal,
        },
        binding: SymbolBinding::Local,
    };
    let elf = write_object_with_data(&[f], &[bytes, alias, parent, named, shared]).unwrap();
    let file = object::File::parse(&*elf).unwrap();
    let target = |reloc: object::Relocation, addend| {
        let RelocationTarget::Symbol(id) = reloc.target() else {
            panic!("expected symbol relocation")
        };
        assert_eq!(reloc.addend(), addend);
        let sym = file.symbol_by_index(id).unwrap();
        assert_eq!(sym.kind(), SymbolKind::Section);
        file.section_by_index(sym.section_index().unwrap()).unwrap()
    };
    let text = file.section_by_name(".text.caller").unwrap();
    let (off, pc) = text.relocations().next().unwrap();
    assert_eq!(off, 3);
    let pointers = target(pc, -4);
    let (off, abs) = pointers.relocations().next().unwrap();
    assert_eq!(off, 0);
    let data = target(abs, 3);
    assert_eq!(data.align(), 32);
    assert_eq!(data.data().unwrap(), b"abcdEFGH");
    let public = file.symbol_by_name(".Lkfrc_const_promoted").unwrap();
    assert_eq!(public.scope(), SymbolScope::Linkage);
    assert_eq!(public.section_index(), Some(data.index()));
    let named = file.symbol_by_name(".Lkfrc_named").unwrap();
    assert_ne!(named.section_index(), Some(data.index()));
}
