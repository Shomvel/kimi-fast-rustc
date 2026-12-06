//! ELF relocatable objects from encoded functions and data objects.
//!
//! The writer is independent of the machine layer: every function arrives as
//! final bytes plus symbolic relocations (`kfrc_body::EncodedFunction`).

use kfrc_body::fx_hash::{HashMap, HashSet};

use object::write::{Object, Relocation, StandardSection, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, RelocationEncoding, RelocationFlags, RelocationKind,
    SymbolFlags, SymbolKind, SymbolScope,
};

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
    let mut object = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
    object.add_file_symbol(b"kfrc".to_vec());
    object.add_section(
        Vec::new(),
        b".note.GNU-stack".to_vec(),
        object::SectionKind::Linker,
    );
    let mut pending_relocations = Vec::new();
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
        let symbol_name = code.function.symbol.clone();
        let text = object.add_section(
            Vec::new(),
            format!(".text.{symbol_name}").into_bytes(),
            StandardSection::Text.kind(),
        );
        let bytes = &code.function.bytes;
        let offset = object.append_section_data(text, bytes, code.function.align.max(1));
        let (scope, weak) = match code.binding {
            SymbolBinding::Global { hidden: false } => (SymbolScope::Dynamic, false),
            SymbolBinding::Global { hidden: true } => (SymbolScope::Linkage, false),
            SymbolBinding::Weak { hidden: false } => (SymbolScope::Dynamic, true),
            SymbolBinding::Weak { hidden: true } => (SymbolScope::Linkage, true),
            SymbolBinding::Local => (SymbolScope::Compilation, false),
        };
        object.add_symbol(Symbol {
            name: symbol_name.into_bytes(),
            value: offset,
            size: bytes.len() as u64,
            kind: SymbolKind::Text,
            scope,
            weak,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
        for relocation in &code.function.relocations {
            let (flags, thread_local) = code_relocation_flags(relocation.kind);
            pending_relocations.push((
                text,
                offset + relocation.offset,
                relocation.target.clone(),
                relocation.addend,
                flags,
                thread_local,
            ));
        }
    }
    for datum in data {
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
            format!("{prefix}.{}", datum.symbol).into_bytes(),
            kind.kind(),
        );
        let offset = if zero_tls || zero_bss {
            object.append_section_bss(section, datum.bytes.len() as u64, datum.align.max(1))
        } else {
            object.append_section_data(section, &datum.bytes, datum.align.max(1))
        };
        let (scope, weak) = match datum.binding {
            DataBinding::Local => (SymbolScope::Compilation, false),
            DataBinding::Global { hidden: true } => (SymbolScope::Linkage, false),
            DataBinding::Global { hidden: false } => (SymbolScope::Dynamic, false),
            DataBinding::Weak { hidden: true } => (SymbolScope::Linkage, true),
            DataBinding::Weak { hidden: false } => (SymbolScope::Dynamic, true),
        };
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
        });
        for relocation in &datum.relocations {
            pending_relocations.push((
                section,
                offset + relocation.offset,
                relocation.target.clone(),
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
    for (section, offset, target, addend, flags, thread_local) in pending_relocations {
        require_storage_kind(&mut storage_kinds, &target, thread_local)?;
        let symbol = match object.symbol_id(target.as_bytes()) {
            Some(symbol) => symbol,
            None => object.add_symbol(Symbol {
                name: target.into_bytes(),
                value: 0,
                size: 0,
                kind: if thread_local {
                    SymbolKind::Tls
                } else {
                    SymbolKind::Unknown
                },
                scope: SymbolScope::Dynamic,
                weak: false,
                section: SymbolSection::Undefined,
                flags: SymbolFlags::None,
            }),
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

#[cfg(test)]
mod bss_tests {
    use super::*;
    use object::{Object as _, ObjectSection as _, SectionKind};

    #[test]
    fn zero_writable_static_uses_bss_section() {
        let data = vec![
            DataObject {
                symbol: "zero_mut".into(),
                bytes: vec![0; 4096],
                align: 16,
                writable: true,
                ..Default::default()
            },
            DataObject {
                symbol: "nonzero_mut".into(),
                bytes: vec![1, 0, 0, 0],
                align: 4,
                writable: true,
                ..Default::default()
            },
            DataObject {
                symbol: "zero_ro".into(),
                bytes: vec![0; 64],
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
}
