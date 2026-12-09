//! Encoded machine code as it enters an object file.
//!
//! A machine layer hands over one `EncodedFunction` per emitted symbol. The
//! record is independent of the instruction selector that produced it: bytes,
//! alignment and the relocations that still name other symbols.

/// ELF text section placement tier for per-function prefixed sections (Backend v3 M1).
///
/// Each function still receives its own unique section (`.text.hot.<sym>`, `.text.<sym>`,
/// or `.text.cold.<sym>`) so linker `--gc-sections` dead-code elimination remains 100% intact
/// while `lld`/`mold`/`ld.bfd` pack hot and cold code onto separate pages.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CodeSectionTier {
    /// Hot loop / Tier 2 code -> `.text.hot.<symbol>`.
    Hot = 0,
    /// Standard / Tier 1 code -> `.text.<symbol>`.
    #[default]
    Normal = 1,
    /// Cold glue / panic / Tier 0 code -> `.text.cold.<symbol>`.
    Cold = 2,
}

impl CodeSectionTier {
    #[inline]
    pub const fn section_prefix(self) -> &'static str {
        match self {
            Self::Hot => ".text.hot.",
            Self::Normal => ".text.",
            Self::Cold => ".text.cold.",
        }
    }

    #[inline]
    pub fn section_name(self, symbol: &str) -> String {
        format!("{}{symbol}", self.section_prefix())
    }
}

/// Final bytes of one function and the symbol references left for the linker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EncodedFunction {
    pub symbol: String,
    pub bytes: Vec<u8>,
    /// Required start alignment in bytes (a power of two).
    pub align: u64,
    pub relocations: Vec<CodeRelocation>,
    /// Per-function ELF section tier (`.text.hot.<sym>` / `.text.<sym>` / `.text.cold.<sym>`).
    pub section_tier: CodeSectionTier,
}

impl EncodedFunction {
    /// Every symbol this code names, in relocation order with repetitions.
    pub fn references(&self) -> impl Iterator<Item = &str> {
        self.relocations
            .iter()
            .map(|relocation| relocation.target.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeRelocation {
    /// Byte offset of the relocated field from the function start.
    pub offset: u64,
    pub target: String,
    /// The addend recorded in the object file, including any correction for
    /// the distance between the field and the end of its instruction.
    pub addend: i64,
    pub kind: CodeRelocationKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CodeRelocationKind {
    /// 32-bit PC-relative branch target, bound directly or through the PLT.
    Call,
    /// 32-bit PC-relative address of the symbol.
    PcRelative,
    /// 32-bit PC-relative address of the symbol's GOT entry.
    GotPcRelative,
    /// 64-bit absolute address of the symbol.
    Absolute64,
    /// 32-bit offset from the thread pointer (local-exec TLS).
    TlsLocalExec,
    /// 32-bit PC-relative address of the symbol's general-dynamic TLS
    /// descriptor; the following call names `__tls_get_addr`.
    TlsGeneralDynamic,
}
