use std::collections::{HashMap, HashSet};

use object::{
    Architecture, BinaryFormat, Object, ObjectKind, ObjectSection, ObjectSymbol, RelocationTarget,
    SectionIndex, SectionKind, SymbolKind,
};

use crate::{
    ArtifactManifest, MAX_LIBRARY_BYTES, direct_handler_symbol, direct_meta_symbol, handler_symbol,
    initializer_symbol,
};

const DIRECT_META_ENTRY_BYTES: usize = 16;
const MANAGED_ENTRY_MIN_BYTES: usize = 4;

/// Static link-time symbol inventory for one actor in a directly linked `program.o`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedActorPlan {
    pub handler_count: usize,
    pub direct_present: Vec<bool>,
    pub direct_meta_bytes: usize,
}

/// Validated static link plan extracted from a compiled `program.o`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedObjectPlan {
    pub actors: Vec<LinkedActorPlan>,
    pub image_bytes: u64,
}

pub fn validate_object_header(obj: &object::File<'_>) -> Result<(), String> {
    if obj.kind() != ObjectKind::Relocatable {
        return Err("module artifact must be a relocatable object file".into());
    }
    let expected_format = if cfg!(target_os = "macos") {
        BinaryFormat::MachO
    } else if cfg!(target_os = "linux") {
        BinaryFormat::Elf
    } else {
        return Err("unsupported host OS for native module object".into());
    };
    if obj.format() != expected_format {
        return Err("module object format does not match host OS".into());
    }
    let expected_arch = if cfg!(target_arch = "aarch64") {
        Architecture::Aarch64
    } else if cfg!(target_arch = "x86_64") {
        Architecture::X86_64
    } else {
        return Err("unsupported host architecture for native module object".into());
    };
    if obj.architecture() != expected_arch {
        return Err("module object architecture does not match host CPU".into());
    }
    Ok(())
}

pub fn classify_sections(
    obj: &object::File<'_>,
) -> Result<(Vec<SectionIndex>, Vec<SectionIndex>), String> {
    let mut text_sections = Vec::new();
    let mut ro_sections = Vec::new();
    let format = obj.format();

    for section in obj.sections() {
        if section.size() == 0 {
            continue;
        }
        let section_name = section.name().unwrap_or("");
        if is_unwind_section(section_name, section.kind()) {
            continue;
        }
        let segment_name = section.segment_name().ok().flatten();
        if is_relro_section(format, segment_name, section_name, section.kind()) {
            ro_sections.push(section.index());
            continue;
        }
        match section.kind() {
            SectionKind::Text => text_sections.push(section.index()),
            SectionKind::ReadOnlyData
            | SectionKind::ReadOnlyString
            | SectionKind::ReadOnlyDataWithRel => ro_sections.push(section.index()),
            kind @ (SectionKind::Data | SectionKind::UninitializedData) => {
                let display_name = if section_name.is_empty() {
                    "<unnamed>"
                } else {
                    section_name
                };
                return Err(format!(
                    "module object contains non-empty writable section `{display_name}` ({kind:?}); native modules must not contain mutable global data"
                ));
            }
            SectionKind::Metadata
            | SectionKind::Debug
            | SectionKind::DebugString
            | SectionKind::Other
            | SectionKind::OtherString
            | SectionKind::Linker
            | SectionKind::Note
            | SectionKind::Unknown => {}
            other => {
                return Err(format!("unsupported object section kind: {other:?}"));
            }
        }
    }
    if text_sections.is_empty() {
        return Err("module object has no executable text section".into());
    }
    Ok((text_sections, ro_sections))
}

pub fn is_unwind_section(name: &str, kind: SectionKind) -> bool {
    if matches!(kind, SectionKind::Elf(object::elf::SHT_X86_64_UNWIND)) {
        return true;
    }
    let name = name.rsplit(',').next().unwrap_or(name);
    matches!(
        name,
        ".eh_frame"
            | ".eh_frame_hdr"
            | ".gcc_except_table"
            | "__eh_frame"
            | "__compact_unwind"
            | "__unwind_info"
    )
}

fn is_relro_section(
    format: BinaryFormat,
    segment_name: Option<&str>,
    section_name: &str,
    kind: SectionKind,
) -> bool {
    match format {
        // ELF marks `.data.rel.ro` sections `SHF_WRITE` so relocations can be patched before
        // protecting the region read-only; `object` therefore reports them as `SectionKind::Data`.
        BinaryFormat::Elf => {
            kind == SectionKind::Data
                && (section_name == ".data.rel.ro" || section_name.starts_with(".data.rel.ro."))
        }
        // Modern Apple toolchains place relocatable read-only data in `__DATA_CONST,__const`,
        // which `object` reports as `SectionKind::Unknown`.
        BinaryFormat::MachO => {
            segment_name == Some("__DATA_CONST")
                && section_name == "__const"
                && matches!(
                    kind,
                    SectionKind::Unknown
                        | SectionKind::ReadOnlyData
                        | SectionKind::ReadOnlyDataWithRel
                )
        }
        _ => false,
    }
}

pub fn strip_symbol_prefix(name: &str) -> &str {
    if cfg!(target_os = "macos") {
        name.strip_prefix('_').unwrap_or(name)
    } else {
        name
    }
}

pub fn is_allowed_builtin_external(name: &str) -> bool {
    matches!(name, "memcpy" | "memmove" | "memset" | "memcmp" | "bcmp")
}

/// Validates a relocatable `program.o` before direct linking by `build-exe`,
/// enforcing the same read-only section constraint (A2a), external symbol
/// allowlist, and entry/metadata bounds as the dynamic in-memory loader.
pub fn inspect_object_for_linking(
    bytes: &[u8],
    manifest: &ArtifactManifest,
) -> Result<LinkedObjectPlan, String> {
    if bytes.len() as u64 > MAX_LIBRARY_BYTES {
        return Err("module object exceeds 64 MiB".into());
    }
    let obj = object::File::parse(bytes).map_err(|error| format!("parse object: {error}"))?;
    validate_object_header(&obj)?;
    let (text_sections, ro_sections) = classify_sections(&obj)?;

    let text_set: HashSet<SectionIndex> = text_sections.iter().copied().collect();
    let ro_set: HashSet<SectionIndex> = ro_sections.iter().copied().collect();

    let mut text_bytes = 0u64;
    let mut ro_bytes = 0u64;
    let mut section_sizes: HashMap<SectionIndex, usize> = HashMap::new();

    for &sec_idx in &text_sections {
        let section = obj
            .section_by_index(sec_idx)
            .map_err(|error| error.to_string())?;
        let align = section_align_u64(section.align())?;
        text_bytes = align_up_u64(text_bytes, align)?;
        let size = section.size();
        section_sizes.insert(
            sec_idx,
            usize::try_from(size).map_err(|_| "section size overflow")?,
        );
        text_bytes = text_bytes.checked_add(size).ok_or("code layout overflow")?;
    }
    for &sec_idx in &ro_sections {
        let section = obj
            .section_by_index(sec_idx)
            .map_err(|error| error.to_string())?;
        let align = section_align_u64(section.align())?;
        ro_bytes = align_up_u64(ro_bytes, align)?;
        let size = section.size();
        section_sizes.insert(
            sec_idx,
            usize::try_from(size).map_err(|_| "section size overflow")?,
        );
        ro_bytes = ro_bytes.checked_add(size).ok_or("rodata layout overflow")?;
    }

    for sec_idx in text_sections.iter().chain(ro_sections.iter()) {
        let section = obj
            .section_by_index(*sec_idx)
            .map_err(|error| error.to_string())?;
        for (_, reloc) in section.relocations() {
            if let RelocationTarget::Symbol(sym_idx) = reloc.target() {
                let sym = obj
                    .symbol_by_index(sym_idx)
                    .map_err(|error| error.to_string())?;
                if sym.is_undefined() {
                    let raw_name = sym.name().map_err(|error| error.to_string())?;
                    let canonical = strip_symbol_prefix(raw_name);
                    if !is_allowed_builtin_external(canonical) {
                        return Err(format!(
                            "module object references unsupported external symbol: {canonical}"
                        ));
                    }
                }
            }
        }
    }

    let mut symbols: HashMap<String, (SectionIndex, usize)> = HashMap::new();
    for sym in obj.symbols() {
        let Some(sec_idx) = sym.section_index() else {
            continue;
        };
        let Some(&sec_size) = section_sizes.get(&sec_idx) else {
            continue;
        };
        if !sym.is_global()
            || !matches!(
                sym.kind(),
                SymbolKind::Text | SymbolKind::Data | SymbolKind::Unknown
            )
        {
            continue;
        }
        let section = obj
            .section_by_index(sec_idx)
            .map_err(|error| error.to_string())?;
        let rel_addr = sym
            .address()
            .checked_sub(section.address())
            .ok_or("symbol address precedes section base")?;
        let sym_off = usize::try_from(rel_addr).map_err(|_| "symbol offset overflow")?;
        let available = sec_size
            .checked_sub(sym_off)
            .ok_or("symbol offset exceeds section bounds")?;
        if let Ok(raw_name) = sym.name() {
            let name = strip_symbol_prefix(raw_name);
            if !name.is_empty() {
                if symbols.contains_key(name) {
                    return Err(format!("duplicate global module symbol: {name}"));
                }
                symbols.insert(name.to_owned(), (sec_idx, available));
            }
        }
    }

    let mut actors = Vec::with_capacity(manifest.actors.len());
    for (actor_idx, actor) in manifest.actors.iter().enumerate() {
        let init_sym = initializer_symbol(actor_idx);
        let &(init_sec, init_avail) = symbols
            .get(&init_sym)
            .ok_or_else(|| format!("missing initializer symbol: {init_sym}"))?;
        if !text_set.contains(&init_sec) || init_avail < MANAGED_ENTRY_MIN_BYTES {
            return Err(format!("invalid initializer symbol: {init_sym}"));
        }

        let mut direct_present = Vec::with_capacity(actor.handlers.len());
        for handler_idx in 0..actor.handlers.len() {
            let h_sym = handler_symbol(actor_idx, handler_idx);
            let &(h_sec, h_avail) = symbols
                .get(&h_sym)
                .ok_or_else(|| format!("missing handler symbol: {h_sym}"))?;
            if !text_set.contains(&h_sec) || h_avail < MANAGED_ENTRY_MIN_BYTES {
                return Err(format!("invalid handler symbol: {h_sym}"));
            }

            let d_sym = direct_handler_symbol(actor_idx, handler_idx);
            if let Some(&(d_sec, d_avail)) = symbols.get(&d_sym) {
                if !text_set.contains(&d_sec) || d_avail < MANAGED_ENTRY_MIN_BYTES {
                    return Err(format!("invalid direct handler symbol: {d_sym}"));
                }
                direct_present.push(true);
            } else {
                direct_present.push(false);
            }
        }

        let meta_sym = direct_meta_symbol(actor_idx);
        let required_meta_bytes = actor
            .handlers
            .len()
            .checked_mul(DIRECT_META_ENTRY_BYTES)
            .ok_or("direct metadata size overflow")?;
        let direct_meta_bytes = if let Some(&(meta_sec, meta_avail)) = symbols.get(&meta_sym) {
            if !ro_set.contains(&meta_sec) {
                return Err(format!(
                    "direct metadata symbol must reside in a read-only section: {meta_sym}"
                ));
            }
            if meta_avail < required_meta_bytes {
                return Err(format!(
                    "direct metadata symbol is shorter than the manifest: {meta_sym}"
                ));
            }
            required_meta_bytes
        } else {
            0
        };

        actors.push(LinkedActorPlan {
            handler_count: actor.handlers.len(),
            direct_present,
            direct_meta_bytes,
        });
    }

    let page = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        16_384u64
    } else {
        4_096u64
    };
    let code_len = align_up_u64(text_bytes.max(1), page)?;
    let ro_len = if ro_bytes > 0 {
        align_up_u64(ro_bytes, page)?
    } else {
        0
    };
    let image_bytes = code_len
        .checked_add(ro_len)
        .ok_or("module image size overflow")?;
    if image_bytes > MAX_LIBRARY_BYTES {
        return Err("mapped module image exceeds 64 MiB".into());
    }
    Ok(LinkedObjectPlan {
        actors,
        image_bytes,
    })
}

fn section_align_u64(align: u64) -> Result<u64, String> {
    let align = align.max(1);
    if !align.is_power_of_two() || align > 65_536 {
        return Err("unsupported section alignment".into());
    }
    Ok(align)
}

fn align_up_u64(value: u64, align: u64) -> Result<u64, String> {
    value
        .checked_add(align - 1)
        .map(|v| v & !(align - 1))
        .ok_or_else(|| "module image layout overflow".into())
}

/// Locates the raw file byte range `(file_offset, available_bytes)` of a
/// read-only data symbol inside a relocatable Mach-O or ELF object file so the
/// code generator can backfill PEI-final read-only tables without recompiling.
pub fn find_rodata_symbol_file_range(
    bytes: &[u8],
    symbol_name: &str,
) -> Result<(usize, usize), String> {
    let obj = object::File::parse(bytes).map_err(|error| format!("parse object: {error}"))?;
    validate_object_header(&obj)?;
    let (_, ro_sections) = classify_sections(&obj)?;
    let ro_set: HashSet<SectionIndex> = ro_sections.into_iter().collect();

    for sym in obj.symbols() {
        let Some(sec_idx) = sym.section_index() else {
            continue;
        };
        if !ro_set.contains(&sec_idx) {
            continue;
        }
        let Ok(raw_name) = sym.name() else {
            continue;
        };
        if strip_symbol_prefix(raw_name) != symbol_name {
            continue;
        }
        let section = obj
            .section_by_index(sec_idx)
            .map_err(|error| error.to_string())?;
        let (sec_file_off, sec_file_size) = section
            .file_range()
            .ok_or_else(|| format!("rodata section for {symbol_name} has no file range"))?;
        let rel_addr = sym
            .address()
            .checked_sub(section.address())
            .ok_or("symbol address precedes section base")?;
        if rel_addr > sec_file_size {
            return Err(format!(
                "symbol offset exceeds section file range: {symbol_name}"
            ));
        }
        let file_off = sec_file_off
            .checked_add(rel_addr)
            .ok_or("symbol file offset overflow")?;
        let available = sec_file_size - rel_addr;
        let file_off = usize::try_from(file_off).map_err(|_| "symbol file offset overflow")?;
        let available = usize::try_from(available).map_err(|_| "symbol size overflow")?;
        if file_off
            .checked_add(available)
            .is_none_or(|end| end > bytes.len())
        {
            return Err(format!(
                "symbol file range exceeds object size: {symbol_name}"
            ));
        }
        return Ok((file_off, available));
    }
    Err(format!(
        "missing read-only symbol in emitted object: {symbol_name}"
    ))
}
