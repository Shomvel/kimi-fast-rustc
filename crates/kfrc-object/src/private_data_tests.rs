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

#[test]
fn shared_relocated_initializers_keep_one_fixup_per_location() {
    let init = |name: &str, target: &str, offset, addend, align| DataObject {
        symbol: name.into(),
        bytes: vec![0; 16].into(),
        align,
        unnamed_address: true,
        relocations: vec![DataRelocation { offset, target: target.into(), addend }],
        ..Default::default()
    };
    let mut named = init("named", "x", 0, 3, 8);
    named.unnamed_address = false;
    let data = [
        init("a", "x", 0, 3, 8),
        init("b", "x", 0, 3, 32),
        init("offset", "x", 8, 3, 8),
        init("target", "y", 0, 3, 8),
        init("addend", "x", 0, 4, 8),
        named,
    ];
    let elf = write_object_with_data(&[], &data).unwrap();
    let file = object::File::parse(&*elf).unwrap();
    let section = |name| file.symbol_by_name(name).unwrap().section_index().unwrap();
    assert_eq!(section("a"), section("b"));
    let first = file.section_by_index(section("a")).unwrap();
    assert_eq!(first.align(), 32);
    let relocs = first.relocations().collect::<Vec<_>>();
    assert_eq!(relocs.len(), 1);
    assert_eq!(relocs[0].0, 0);
    assert_eq!(relocs[0].1.addend(), 3);
    for other in ["offset", "target", "addend", "named"] {
        assert_ne!(section(other), section("a"));
    }
}

#[test]
fn only_single_terminated_anonymous_byte_strings_are_mergeable() {
    let literal = |name: &str, bytes: &[u8]| DataObject {
        symbol: name.into(),
        bytes: bytes.to_vec().into(),
        align: 1,
        unnamed_address: true,
        ..Default::default()
    };
    let data = [
        literal("single", b"tail\0"),
        literal("interior", b"a\0b\0"),
        literal("slice", b"plain"),
        literal("weak_align", b"wide\0"),
        DataObject { align: 8, ..literal("strong_align", b"wide\0") },
        DataObject { writable: true, ..literal("writable", b"tail\0") },
        DataObject { unnamed_address: false, ..literal("addressed", b"tail\0") },
        DataObject { thread_local: true, ..literal("tls", b"tail\0") },
        DataObject { binding: DataBinding::Global { hidden: false }, ..literal("global", b"named\0") },
    ];
    let elf = write_object_with_data(&[], &data).unwrap();
    let file = object::File::parse(&*elf).unwrap();
    let flags = u64::from(object::elf::SHF_STRINGS | object::elf::SHF_MERGE);
    for d in &data {
        let sym = file.symbol_by_name(&d.symbol).unwrap();
        let s = file.section_by_index(sym.section_index().unwrap()).unwrap();
        let object::SectionFlags::Elf { sh_flags } = s.flags() else { unreachable!() };
        assert_eq!(sh_flags & flags, if d.symbol == "single" { flags } else { 0 }, "{}", d.symbol);
        assert_eq!(s.data().unwrap(), d.bytes.as_slice());
    }
}
