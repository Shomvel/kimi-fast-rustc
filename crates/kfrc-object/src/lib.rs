//! ELF relocatable objects from encoded functions and data objects.
//!
//! The writer is independent of the machine layer: every function arrives as
//! final bytes plus symbolic relocations (`kfrc_body::EncodedFunction`).

#![forbid(unsafe_code)]

use kfrc_body::fx_hash::{HashMap, HashSet};

use object::write::{Object, Relocation, StandardSection, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, RelocationEncoding, RelocationFlags, RelocationKind,
    SymbolFlags, SymbolKind, SymbolScope,
};

pub use kfrc_body::CodeSectionTier;
use kfrc_body::{CodeRelocationKind, DataBinding, DataObject, EncodedFunction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolBinding {
    /// Visible to other objects (`STB_GLOBAL`).
    Global { hidden: bool },
    /// Weakly bound across objects (`STB_WEAK`), deduplicated by the linker.
    Weak { hidden: bool },
    /// Only within this object (`STB_LOCAL`).
    Local,
}

/// One function symbol of an object file.
pub struct ObjectFunction {
    pub function: EncodedFunction,
    pub binding: SymbolBinding,
}

#[derive(Debug)]
pub enum ObjectError {
    Write(object::write::Error),
    SymbolKindMismatch { symbol: String, thread_local: bool },
    DuplicateSymbol(String),
}

impl std::fmt::Display for ObjectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateSymbol(symbol) => write!(
                formatter,
                "duplicate definition of `{symbol}` in one object"
            ),
            Self::SymbolKindMismatch {
                symbol,
                thread_local,
            } => write!(
                formatter,
                "symbol `{symbol}` is used as {} but has a conflicting storage kind",
                if *thread_local {
                    "TLS"
                } else {
                    "ordinary storage"
                }
            ),
            Self::Write(error) => write!(formatter, "writing the object failed: {error}"),
        }
    }
}

impl std::error::Error for ObjectError {}

/// Writes independently collectable function sections with `R_X86_64_PLT32`
/// relocations for calls. Symbols retain identity; sections are not mergeable.
pub fn write_object(functions: &[ObjectFunction]) -> Result<Vec<u8>, ObjectError> {
    write_object_with_data(functions, &[])
}

pub fn write_object_with_data(
    functions: &[ObjectFunction],
    data: &[DataObject],
) -> Result<Vec<u8>, ObjectError> {
    write_object_with_data_and_weak_refs(functions, data, &HashSet::default())
}

/// Emit an ELF64 object file for `functions` and `data`, marking any undefined
/// external symbol present in `weak_undefined_refs` as `STB_WEAK` (`SHN_UNDEF`, L39/L51).
///
/// Unconditional object-level function ICF is intentionally disabled here so `Safe ICF`
/// in `kfrc-cfg::program` is the sole ICF truth source and never collapses distinct
/// address-sensitive functions or 5-byte tail-jmp thunks onto the same section offset.
pub fn write_object_with_data_and_weak_refs(
    functions: &[ObjectFunction],
    data: &[DataObject],
    weak_undefined_refs: &HashSet<&str>,
) -> Result<Vec<u8>, ObjectError> {
    write_object_with_init_array(functions, data, weak_undefined_refs, &[])
}

/// Non-allocated `SHF_EXCLUDE` ELF section name carrying serialized `kfrc-cfg` IR inside `.rlib`
/// object members for cross-process Thin/Fat LTO (automatically stripped from linked binaries).
pub const KFRC_IR_SECTION_NAME: &str = ".kfrc.ir";

/// Emit an ELF64 object file with optional `.init_array` constructor function symbols
/// (Backend v3 M5 S6: used for one-shot `.init_array` `__kfrc_init_cpu_caps` startup
/// initialization with `Weak { hidden: true }` deduplication across crates).
pub fn write_object_with_init_array(
    functions: &[ObjectFunction],
    data: &[DataObject],
    weak_undefined_refs: &HashSet<&str>,
    init_array_symbols: &[&str],
) -> Result<Vec<u8>, ObjectError> {
    write_object_with_options(functions, data, weak_undefined_refs, init_array_symbols, None)
}

/// Emit an ELF64 object file with optional `.init_array` entries and an optional non-allocated
/// `SHF_EXCLUDE` `.kfrc.ir` section for cross-process LTO persistence inside `.rlib` archives.
pub fn write_object_with_options(
    functions: &[ObjectFunction],
    data: &[DataObject],
    weak_undefined_refs: &HashSet<&str>,
    init_array_symbols: &[&str],
    kfrc_ir_payload: Option<&[u8]>,
) -> Result<Vec<u8>, ObjectError> {
    let mut object = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
    object.add_file_symbol(b"kfrc".to_vec());
    object.add_section(
        Vec::new(),
        b".note.GNU-stack".to_vec(),
        object::SectionKind::Linker,
    );
    let mut pending_relocations: Vec<(
        object::write::SectionId,
        u64,
        &str,
        i64,
        RelocationFlags,
        bool,
    )> = Vec::new();
    let mut sym_ids: HashMap<&str, object::write::SymbolId> =
        HashMap::with_capacity_and_hasher(functions.len() + data.len() + 64, Default::default());
    let mut storage_kinds = HashMap::default();
    let mut definitions = HashSet::default();
    for datum in data {
        if !definitions.insert(datum.symbol.as_str()) {
            return Err(ObjectError::DuplicateSymbol(datum.symbol.clone()));
        }
        require_storage_kind(&mut storage_kinds, &datum.symbol, datum.thread_local)?;
    }
    for function in functions {
        if !definitions.insert(function.function.symbol.as_str()) {
            return Err(ObjectError::DuplicateSymbol(
                function.function.symbol.clone(),
            ));
        }
        require_storage_kind(&mut storage_kinds, &function.function.symbol, false)?;
    }
    for code in functions {
        let symbol_name = &code.function.symbol;
        let bytes = &code.function.bytes;
        let (scope, weak) = match code.binding {
            SymbolBinding::Global { hidden: false } => (SymbolScope::Dynamic, false),
            SymbolBinding::Global { hidden: true } => (SymbolScope::Linkage, false),
            SymbolBinding::Weak { hidden: false } => (SymbolScope::Dynamic, true),
            SymbolBinding::Weak { hidden: true } => (SymbolScope::Linkage, true),
            SymbolBinding::Local => (SymbolScope::Compilation, false),
        };
        let text = object.add_section(
            Vec::new(),
            code.function.section_tier.section_name(symbol_name).into_bytes(),
            StandardSection::Text.kind(),
        );
        let offset = object.append_section_data(text, bytes, code.function.align.max(1));
        let sid = object.add_symbol(Symbol {
            name: symbol_name.as_bytes().to_vec(),
            value: offset,
            size: bytes.len() as u64,
            kind: SymbolKind::Text,
            scope,
            weak,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
        sym_ids.insert(code.function.symbol.as_str(), sid);
        for relocation in &code.function.relocations {
            let (flags, thread_local) = code_relocation_flags(relocation.kind);
            pending_relocations.push((
                text,
                offset + relocation.offset,
                relocation.target.as_str(),
                relocation.addend,
                flags,
                thread_local,
            ));
        }
    }
    let layout = data_layout(data);
    let mut emitted_data_sections: Vec<Option<(object::write::SectionId, u64)>> =
        vec![None; data.len()];
    for (idx, datum) in data.iter().enumerate() {
        let (scope, weak) = match datum.binding {
            DataBinding::Local => (SymbolScope::Compilation, false),
            DataBinding::Global { hidden: true } => (SymbolScope::Linkage, false),
            DataBinding::Global { hidden: false } => (SymbolScope::Dynamic, false),
            DataBinding::Weak { hidden: true } => (SymbolScope::Linkage, true),
            DataBinding::Weak { hidden: false } => (SymbolScope::Dynamic, true),
        };
        // Only internal, address-insignificant constants can use a section
        // symbol. Each blob owns the start of its section, so both PC-relative
        // references and pointers in initializers keep their original addends.
        let owner = layout[idx].owner;
        let merge_string = layout[owner].merge_string;
        let private = !merge_string && datum.binding == DataBinding::Local
            && datum.unnamed_address
            && !datum.writable
            && !datum.thread_local
            && datum.symbol.starts_with(".Lkfrc_");
        let (section, offset) = if owner != idx {
            emitted_data_sections[owner].expect("canonical data precedes alias")
        } else {
            let all_zero =
                datum.relocations.is_empty() && datum.bytes.iter().all(|byte| *byte == 0);
            let zero_tls = datum.thread_local && all_zero;
            let zero_bss = !datum.thread_local && datum.writable && all_zero;
            let (prefix, kind) = if zero_tls {
                (".tbss", StandardSection::UninitializedTls)
            } else if datum.thread_local {
                (".tdata", StandardSection::Tls)
            } else if zero_bss {
                (".bss", StandardSection::UninitializedData)
            } else if datum.writable {
                (".data", StandardSection::Data)
            } else if datum.relocations.is_empty() {
                (".rodata", StandardSection::ReadOnlyData)
            } else {
                (".data.rel.ro", StandardSection::ReadOnlyDataWithRel)
            };
            let section = object.add_section(
                Vec::new(),
                if merge_string {
                    b".rodata.str1.1".to_vec()
                } else if private {
                    format!("{prefix}.c{idx:x}").into_bytes()
                } else {
                    format!("{prefix}.{}", datum.symbol).into_bytes()
                },
                if merge_string { object::SectionKind::ReadOnlyString } else { kind.kind() },
            );
            let offset = if zero_tls || zero_bss {
                object.append_section_bss(section, datum.bytes.len() as u64, layout[idx].align)
            } else {
                object.append_section_data(section, &datum.bytes, layout[idx].align)
            };
            emitted_data_sections[idx] = Some((section, offset));
            (section, offset)
        };
        let sid = if private {
            debug_assert_eq!(offset, 0);
            object.section_symbol(section)
        } else {
            object.add_symbol(Symbol {
                name: datum.symbol.as_bytes().to_vec(),
                value: offset,
                size: datum.bytes.len() as u64,
                kind: if datum.thread_local {
                    SymbolKind::Tls
                } else {
                    SymbolKind::Data
                },
                scope,
                weak,
                section: SymbolSection::Section(section),
                flags: SymbolFlags::None,
            })
        };
        sym_ids.insert(datum.symbol.as_str(), sid);
        if owner != idx {
            continue; // Emit the shared initializer's relocations exactly once.
        }
        for relocation in &datum.relocations {
            pending_relocations.push((
                section,
                offset + relocation.offset,
                relocation.target.as_str(),
                relocation.addend,
                RelocationFlags::Generic {
                    kind: RelocationKind::Absolute,
                    encoding: RelocationEncoding::Generic,
                    size: 64,
                },
                false,
            ));
        }
    }
    if !init_array_symbols.is_empty() {
        let init_sec = object.add_section(
            Vec::new(),
            b".init_array".to_vec(),
            object::SectionKind::Elf(object::elf::SHT_INIT_ARRAY),
        );
        object.section_mut(init_sec).flags = object::SectionFlags::Elf {
            sh_flags: u64::from(object::elf::SHF_ALLOC | object::elf::SHF_WRITE),
        };
        for &init_sym in init_array_symbols {
            let off = object.append_section_data(init_sec, &[0u8; 8], 8);
            pending_relocations.push((
                init_sec,
                off,
                init_sym,
                0,
                RelocationFlags::Generic {
                    kind: RelocationKind::Absolute,
                    encoding: RelocationEncoding::Generic,
                    size: 64,
                },
                false,
            ));
        }
    }
    if let Some(payload) = kfrc_ir_payload
        && !payload.is_empty()
    {
        let ir_sec = object.add_section(
            Vec::new(),
            KFRC_IR_SECTION_NAME.as_bytes().to_vec(),
            object::SectionKind::Metadata,
        );
        object.section_mut(ir_sec).flags = object::SectionFlags::Elf {
            sh_flags: u64::from(object::elf::SHF_EXCLUDE),
        };
        object.append_section_data(ir_sec, payload, 1);
    }
    for (section, offset, target, addend, flags, thread_local) in pending_relocations {
        require_storage_kind(&mut storage_kinds, target, thread_local)?;
        let symbol = match sym_ids.get(target).copied() {
            Some(symbol) => symbol,
            None => {
                let sid = object.add_symbol(Symbol {
                    name: target.as_bytes().to_vec(),
                    value: 0,
                    size: 0,
                    kind: if thread_local {
                        SymbolKind::Tls
                    } else {
                        SymbolKind::Unknown
                    },
                    scope: SymbolScope::Dynamic,
                    weak: weak_undefined_refs.contains(target),
                    section: SymbolSection::Undefined,
                    flags: SymbolFlags::None,
                });
                sym_ids.insert(target, sid);
                sid
            }
        };
        object
            .add_relocation(
                section,
                Relocation {
                    offset,
                    symbol,
                    addend,
                    flags,
                },
            )
            .map_err(ObjectError::Write)?;
    }
    object.write().map_err(ObjectError::Write)
}

struct DataLayout {
    owner: usize,
    align: u64,
    merge_string: bool,
}

fn data_layout(data: &[DataObject]) -> Vec<DataLayout> {
    // Initializers always use absolute 64-bit relocations. Offsets, target
    // symbols and addends are all part of the value.
    let mut owners = HashMap::default();
    let mut layout: Vec<DataLayout> = Vec::with_capacity(data.len());
    for (idx, d) in data.iter().enumerate() {
        let local = d.binding == DataBinding::Local;
        let fold = d.unnamed_address && !d.writable && !d.thread_local
            && !d.bytes.is_empty() && (local || d.relocations.is_empty());
        let owner = if fold {
            *owners.entry((d.bytes.as_slice(), d.relocations.as_slice())).or_insert(idx)
        } else {
            idx
        };
        // ELF may split at *every* NUL or fold a suffix. Never split a
        // byte slice, relax stronger alignment, or merge a named definition.
        let merge_string = fold && local && d.relocations.is_empty() && d.align <= 1
            && d.bytes.split_last().is_some_and(|(&end, rest)| end == 0 && !rest.contains(&0));
        layout.push(DataLayout { owner, align: d.align.max(1), merge_string });
        if owner != idx {
            layout[owner].align = layout[owner].align.max(d.align);
            layout[owner].merge_string &= merge_string;
        }
    }
    layout
}

/// The object-file relocation of one code reference, and whether its target
/// is thread-local storage.
fn code_relocation_flags(kind: CodeRelocationKind) -> (RelocationFlags, bool) {
    match kind {
        CodeRelocationKind::Call => (
            RelocationFlags::Generic {
                kind: RelocationKind::PltRelative,
                encoding: RelocationEncoding::X86Branch,
                size: 32,
            },
            false,
        ),
        CodeRelocationKind::PcRelative => (
            RelocationFlags::Generic {
                kind: RelocationKind::Relative,
                encoding: RelocationEncoding::Generic,
                size: 32,
            },
            false,
        ),
        CodeRelocationKind::GotPcRelative => (
            RelocationFlags::Elf {
                r_type: object::elf::R_X86_64_GOTPCREL,
            },
            false,
        ),
        CodeRelocationKind::Absolute64 => (
            RelocationFlags::Generic {
                kind: RelocationKind::Absolute,
                encoding: RelocationEncoding::Generic,
                size: 64,
            },
            false,
        ),
        CodeRelocationKind::TlsLocalExec => (
            RelocationFlags::Elf {
                r_type: object::elf::R_X86_64_TPOFF32,
            },
            true,
        ),
        CodeRelocationKind::TlsGeneralDynamic => (
            RelocationFlags::Elf {
                r_type: object::elf::R_X86_64_TLSGD,
            },
            true,
        ),
    }
}

fn require_storage_kind(
    kinds: &mut HashMap<String, bool>,
    symbol: &str,
    thread_local: bool,
) -> Result<(), ObjectError> {
    match kinds.get(symbol) {
        Some(existing) if *existing != thread_local => Err(ObjectError::SymbolKindMismatch {
            symbol: symbol.to_owned(),
            thread_local,
        }),
        Some(_) => Ok(()),
        None => {
            kinds.insert(symbol.to_owned(), thread_local);
            Ok(())
        }
    }
}

/// Extracted machine code and 32-bit PC-relative relocations from an assembled x86-64 ELF object.
/// Ported from `0xtlt/forge` (`crates/rustc_codegen_forge/src/asm_x86_inline.rs`, MIT OR Apache-2.0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedX86Asm {
    pub code: Vec<u8>,
    pub align: u64,
    /// `(offset, kind ('c' = PLT32, 'p' = PC32, 'g' = GOTPCREL), symbol, addend)`.
    pub relocs: Vec<(u32, char, String, i64)>,
}

/// Extract the raw `.kfrc.ir` section bytes from an ELF64 object member, if present.
pub fn extract_kfrc_ir_from_elf(elf: &[u8]) -> Option<Vec<u8>> {
    use object::{Object as _, ObjectSection as _};
    let file = object::File::parse(elf).ok()?;
    let sec = file.section_by_name(KFRC_IR_SECTION_NAME)?;
    let data = sec.data().ok()?;
    (!data.is_empty()).then(|| data.to_vec())
}

/// Extract the single `.text` section bytes and 32-bit relocations from an x86-64 ELF object
/// emitted by a system assembler for an inline `asm!` template.
pub fn extract_x86_64_asm_elf(obj: &[u8]) -> Result<ExtractedX86Asm, &'static str> {
    use object::{
        Object as _, ObjectSection as _, ObjectSymbol as _, RelocationFlags, RelocationTarget,
        SectionKind, SymbolKind,
    };
    let file = object::File::parse(obj).map_err(|_| "unreadable assembler output")?;
    let mut text = None;
    for s in file.sections() {
        match s.kind() {
            _ if s.size() == 0 => {}
            SectionKind::Text if text.is_none() => text = Some(s),
            SectionKind::Metadata
            | SectionKind::Note
            | SectionKind::Linker
            | SectionKind::Debug
            | SectionKind::DebugString
            | SectionKind::OtherString => {}
            _ => return Err("inline asm template emits data or a second section"),
        }
    }
    if file.symbols().any(|s| {
        s.section_index().is_some() && !matches!(s.kind(), SymbolKind::Section | SymbolKind::File)
    }) {
        return Err("inline asm template defines a symbol");
    }
    let Some(text) = text else {
        return Ok(ExtractedX86Asm {
            code: Vec::new(),
            align: 1,
            relocs: Vec::new(),
        });
    };
    let align = text.align().max(1);
    let code = text
        .data()
        .map_err(|_| "unreadable assembler output")?
        .to_vec();
    let mut relocs = Vec::new();
    for (offset, r) in text.relocations() {
        let RelocationTarget::Symbol(idx) = r.target() else {
            return Err("inline asm relocation is not against a symbol");
        };
        let sym = file
            .symbol_by_index(idx)
            .map_err(|_| "unreadable assembler output")?;
        let kind = match r.flags() {
            _ if r.size() != 32 || !sym.is_undefined() => {
                return Err("inline asm relocation is not a 32-bit reference to an external symbol");
            }
            RelocationFlags::Elf {
                r_type: object::elf::R_X86_64_PC32,
            } => 'p',
            RelocationFlags::Elf {
                r_type: object::elf::R_X86_64_PLT32,
            } => 'c',
            RelocationFlags::Elf {
                r_type:
                    object::elf::R_X86_64_GOTPCREL
                    | object::elf::R_X86_64_GOTPCRELX
                    | object::elf::R_X86_64_REX_GOTPCRELX,
            } => 'g',
            _ => return Err("inline asm relocation kind is not supported"),
        };
        let name = sym
            .name()
            .map_err(|_| "unreadable assembler output")?
            .to_string();
        relocs.push((
            u32::try_from(offset).map_err(|_| "inline asm template too large")?,
            kind,
            name,
            r.addend(),
        ));
    }
    Ok(ExtractedX86Asm {
        code,
        align,
        relocs,
    })
}

#[cfg(test)]
mod private_data_tests;

#[cfg(test)]
mod bss_tests {
    use super::*;
    use object::{Object as _, ObjectSection as _, SectionKind};

    #[test]
    fn zero_writable_static_uses_bss_section() {
        let data = vec![
            DataObject {
                symbol: "zero_mut".into(),
                bytes: vec![0; 4096].into(),
                align: 16,
                writable: true,
                ..Default::default()
            },
            DataObject {
                symbol: "nonzero_mut".into(),
                bytes: vec![1, 0, 0, 0].into(),
                align: 4,
                writable: true,
                ..Default::default()
            },
            DataObject {
                symbol: "zero_ro".into(),
                bytes: vec![0; 64].into(),
                align: 8,
                writable: false,
                ..Default::default()
            },
        ];
        let elf_bytes = write_object_with_data(&[], &data).unwrap();
        // A 4096-byte zero writable static in `.bss` must not inflate the ELF file.
        assert!(elf_bytes.len() < 4096, "ELF was {} bytes", elf_bytes.len());
        let parsed = object::File::parse(&*elf_bytes).unwrap();
        let bss = parsed.section_by_name(".bss.zero_mut").expect(".bss section");
        assert_eq!(bss.kind(), SectionKind::UninitializedData);
        assert_eq!(bss.size(), 4096);
        let data_sec = parsed
            .section_by_name(".data.nonzero_mut")
            .expect(".data section");
        assert_eq!(data_sec.kind(), SectionKind::Data);
        let ro_sec = parsed
            .section_by_name(".rodata.zero_ro")
            .expect(".rodata section");
        assert_eq!(ro_sec.kind(), SectionKind::ReadOnlyData);
    }

    #[test]
    fn icf_folds_identical_functions_and_unnamed_rodata() {
        use kfrc_body::CodeRelocation;
        use object::ObjectSymbol as _;

        let f1 = ObjectFunction {
            function: EncodedFunction {
                symbol: "fn_a".into(),
                bytes: vec![0x48, 0x89, 0xf8, 0xc3], // mov rax, rdi; ret
                align: 8,
                relocations: vec![],
                section_tier: CodeSectionTier::Normal,
            },
            binding: SymbolBinding::Local,
        };
        let f2 = ObjectFunction {
            function: EncodedFunction {
                symbol: "fn_b".into(),
                bytes: vec![0x48, 0x89, 0xf8, 0xc3],
                align: 16,
                relocations: vec![],
                section_tier: CodeSectionTier::Normal,
            },
            binding: SymbolBinding::Global { hidden: true },
        };
        let f3 = ObjectFunction {
            function: EncodedFunction {
                symbol: "fn_c".into(),
                bytes: vec![0x48, 0x89, 0xf8, 0xc3],
                align: 8,
                relocations: vec![CodeRelocation {
                    offset: 0,
                    target: "ext".into(),
                    kind: CodeRelocationKind::Call,
                    addend: -4,
                }],
                section_tier: CodeSectionTier::Normal,
            },
            binding: SymbolBinding::Local,
        };
        let d1 = DataObject {
            symbol: "ro_unnamed_1".into(),
            bytes: vec![1, 2, 3, 4, 5, 6, 7, 8].into(),
            align: 4,
            writable: false,
            unnamed_address: true,
            ..Default::default()
        };
        let d2 = DataObject {
            symbol: "ro_unnamed_2".into(),
            bytes: vec![1, 2, 3, 4, 5, 6, 7, 8].into(),
            align: 8,
            writable: false,
            unnamed_address: true,
            ..Default::default()
        };
        let d3 = DataObject {
            symbol: "ro_named".into(),
            bytes: vec![1, 2, 3, 4, 5, 6, 7, 8].into(),
            align: 8,
            writable: false,
            unnamed_address: false,
            ..Default::default()
        };
        let elf = write_object_with_data(&[f1, f2, f3], &[d1, d2, d3]).unwrap();
        let parsed = object::File::parse(&*elf).unwrap();

        // Stage 5: unconditional function ICF is disabled in kfrc-object so fn_a, fn_b, fn_c
        // all keep distinct `.text` sections (preserving &f2 != &f3 pointer identity!).
        let sym_a = parsed.symbols().find(|s| s.name() == Ok("fn_a")).unwrap();
        let sym_b = parsed.symbols().find(|s| s.name() == Ok("fn_b")).unwrap();
        let sym_c = parsed.symbols().find(|s| s.name() == Ok("fn_c")).unwrap();
        assert_ne!(sym_a.section_index(), sym_b.section_index());
        assert_ne!(sym_a.section_index(), sym_c.section_index());
        let text_b = parsed.section_by_index(sym_b.section_index().unwrap()).unwrap();
        assert_eq!(text_b.align(), 16);

        // ro_unnamed_1 and ro_unnamed_2 share one .rodata section; ro_named stays separate.
        let r1 = parsed.symbols().find(|s| s.name() == Ok("ro_unnamed_1")).unwrap();
        let r2 = parsed.symbols().find(|s| s.name() == Ok("ro_unnamed_2")).unwrap();
        let r3 = parsed.symbols().find(|s| s.name() == Ok("ro_named")).unwrap();
        assert_eq!(r1.section_index(), r2.section_index());
        assert_ne!(r1.section_index(), r3.section_index());
        let ro_sec = parsed.section_by_index(r1.section_index().unwrap()).unwrap();
        assert_eq!(ro_sec.align(), 8);
    }

    #[test]
    fn weak_undefined_refs_emit_stb_weak() {
        use kfrc_body::CodeRelocation;
        use object::ObjectSymbol as _;

        let caller = ObjectFunction {
            function: EncodedFunction {
                symbol: "caller".into(),
                bytes: vec![0xE8, 0, 0, 0, 0, 0xC3],
                align: 1,
                relocations: vec![
                    CodeRelocation {
                        offset: 1,
                        target: "opt_weak_ext".into(),
                        kind: CodeRelocationKind::Call,
                        addend: -4,
                    },
                    CodeRelocation {
                        offset: 1,
                        target: "req_strong_ext".into(),
                        kind: CodeRelocationKind::Call,
                        addend: -4,
                    },
                ],
                section_tier: CodeSectionTier::Normal,
            },
            binding: SymbolBinding::Global { hidden: false },
        };
        let mut weak_refs = HashSet::default();
        weak_refs.insert("opt_weak_ext");
        let elf = write_object_with_data_and_weak_refs(&[caller], &[], &weak_refs).unwrap();
        let parsed = object::File::parse(&*elf).unwrap();
        let weak_sym = parsed
            .symbols()
            .find(|s| s.name() == Ok("opt_weak_ext"))
            .unwrap();
        let strong_sym = parsed
            .symbols()
            .find(|s| s.name() == Ok("req_strong_ext"))
            .unwrap();
        assert!(weak_sym.is_undefined() && weak_sym.is_weak());
        assert!(strong_sym.is_undefined() && !strong_sym.is_weak());
    }

    #[test]
    fn prefixed_text_sections_preserve_per_function_gc() {
        use object::ObjectSymbol as _;

        let mk = |sym: &str, tier: CodeSectionTier| ObjectFunction {
            function: EncodedFunction {
                symbol: sym.into(),
                bytes: vec![0xC3],
                align: 1,
                relocations: vec![],
                section_tier: tier,
            },
            binding: SymbolBinding::Global { hidden: false },
        };
        let elf = write_object(&[
            mk("hot_kernel", CodeSectionTier::Hot),
            mk("warm_logic", CodeSectionTier::Normal),
            mk("cold_panic", CodeSectionTier::Cold),
        ])
        .unwrap();
        let parsed = object::File::parse(&*elf).unwrap();
        let sec_of = |name: &str| {
            let sym = parsed.symbols().find(|s| s.name() == Ok(name)).unwrap();
            let idx = sym.section_index().unwrap();
            (
                idx,
                parsed.section_by_index(idx).unwrap().name().unwrap().to_owned(),
            )
        };
        let (hi, hn) = sec_of("hot_kernel");
        let (wi, wn) = sec_of("warm_logic");
        let (ci, cn) = sec_of("cold_panic");
        assert_eq!(hn, ".text.hot.hot_kernel");
        assert_eq!(wn, ".text.warm_logic");
        assert_eq!(cn, ".text.cold.cold_panic");
        assert_ne!(hi, wi);
        assert_ne!(hi, ci);
        assert_ne!(wi, ci);
    }

    #[test]
    fn kfrc_ir_section_is_non_alloc_shf_exclude() {
        let payload = b"KFRCIR\x00\x01test-payload";
        let f = ObjectFunction {
            function: EncodedFunction {
                symbol: "f".into(),
                bytes: vec![0xC3],
                align: 1,
                relocations: vec![],
                section_tier: CodeSectionTier::Normal,
            },
            binding: SymbolBinding::Global { hidden: false },
        };
        let elf = write_object_with_options(&[f], &[], &HashSet::default(), &[], Some(payload))
            .unwrap();
        let parsed = object::File::parse(&*elf).unwrap();
        let sec = parsed
            .section_by_name(KFRC_IR_SECTION_NAME)
            .expect(".kfrc.ir section missing");
        match sec.flags() {
            object::SectionFlags::Elf { sh_flags } => {
                assert_ne!(sh_flags & u64::from(object::elf::SHF_EXCLUDE), 0);
                assert_eq!(sh_flags & u64::from(object::elf::SHF_ALLOC), 0);
            }
            other => panic!("unexpected section flags: {other:?}"),
        }
        assert_eq!(extract_kfrc_ir_from_elf(&elf).as_deref(), Some(payload.as_slice()));
    }
}
