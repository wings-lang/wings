use object::{
    Architecture, BinaryFormat, Object, ObjectKind, ObjectSection, SectionIndex, SectionKind,
};

pub(super) fn validate_object_header(obj: &object::File<'_>) -> Result<(), String> {
    if obj.kind() != ObjectKind::Relocatable {
        return Err("module artifact must be a relocatable object file".into());
    }
    let expected_format = if cfg!(target_os = "macos") {
        BinaryFormat::MachO
    } else if cfg!(target_os = "linux") {
        BinaryFormat::Elf
    } else {
        return Err("unsupported host OS for in-memory code loader".into());
    };
    if obj.format() != expected_format {
        return Err("module object format does not match host OS".into());
    }
    let expected_arch = if cfg!(target_arch = "aarch64") {
        Architecture::Aarch64
    } else if cfg!(target_arch = "x86_64") {
        Architecture::X86_64
    } else {
        return Err("unsupported host architecture for in-memory code loader".into());
    };
    if obj.architecture() != expected_arch {
        return Err("module object architecture does not match host CPU".into());
    }
    Ok(())
}

pub(super) fn classify_sections(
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

pub(super) fn is_unwind_section(name: &str, kind: SectionKind) -> bool {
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
