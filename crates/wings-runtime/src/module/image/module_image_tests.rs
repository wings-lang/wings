use super::{
    LoadedCodeImage, align_up, classify_sections, resolve_builtin_external, section_align,
    strip_symbol_prefix,
};
use crate::{ResourceAccount, Resources};
use object::write::{Object, Relocation, SectionId, StandardSection, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, RelocationEncoding, RelocationFlags, RelocationKind,
    SymbolFlags, SymbolKind, SymbolScope,
};
use std::sync::atomic::{AtomicU32, Ordering};
use wings_artifact::MAX_LIBRARY_BYTES;

fn host_format() -> (BinaryFormat, Architecture) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        (BinaryFormat::MachO, Architecture::Aarch64)
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        (BinaryFormat::MachO, Architecture::X86_64)
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        (BinaryFormat::Elf, Architecture::Aarch64)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        (BinaryFormat::Elf, Architecture::X86_64)
    }
}

fn host_object() -> Object<'static> {
    let (format, architecture) = host_format();
    Object::new(format, architecture, Endianness::Little)
}

fn text_symbol(name: &[u8], section: SectionId, value: u64, size: u64) -> Symbol {
    Symbol {
        name: name.to_vec(),
        value,
        size,
        kind: SymbolKind::Text,
        scope: SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Section(section),
        flags: SymbolFlags::None,
    }
}

fn undefined_symbol(name: &[u8]) -> Symbol {
    Symbol {
        name: name.to_vec(),
        value: 0,
        size: 0,
        kind: SymbolKind::Text,
        scope: SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Undefined,
        flags: SymbolFlags::None,
    }
}

fn absolute_flags() -> RelocationFlags {
    RelocationFlags::Generic {
        kind: RelocationKind::Absolute,
        encoding: RelocationEncoding::Generic,
        size: 64,
    }
}

fn data_symbol(name: &[u8], section: SectionId, value: u64, size: u64) -> Symbol {
    Symbol {
        name: name.to_vec(),
        value,
        size,
        kind: SymbolKind::Data,
        scope: SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Section(section),
        flags: SymbolFlags::None,
    }
}

fn minimal_object() -> Vec<u8> {
    let mut obj = host_object();
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 16], 4);
    obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    obj.write().unwrap()
}

#[test]
fn header_validation_rejects_mismatched_format_and_architecture() {
    let bytes = minimal_object();
    let parsed = object::File::parse(&bytes[..]).unwrap();
    assert!(super::header::validate_object_header(&parsed).is_ok());

    let (format, architecture) = host_format();
    let wrong_format = if format == BinaryFormat::MachO {
        BinaryFormat::Elf
    } else {
        BinaryFormat::MachO
    };
    let mut obj = Object::new(wrong_format, architecture, Endianness::Little);
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 8], 4);
    let bytes = obj.write().unwrap();
    let parsed = object::File::parse(&bytes[..]).unwrap();
    assert!(super::header::validate_object_header(&parsed).is_err());

    let wrong_arch = if architecture == Architecture::Aarch64 {
        Architecture::X86_64
    } else {
        Architecture::Aarch64
    };
    let mut obj = Object::new(format, wrong_arch, Endianness::Little);
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 8], 4);
    let bytes = obj.write().unwrap();
    let parsed = object::File::parse(&bytes[..]).unwrap();
    assert!(super::header::validate_object_header(&parsed).is_err());
}

#[test]
fn load_bytes_maps_text_and_reports_symbols() {
    let mut obj = host_object();
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 16], 4);
    obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    obj.add_symbol(text_symbol(b"helper", text, 8, 8));
    let bytes = obj.write().unwrap();

    let image = LoadedCodeImage::load_bytes(&bytes, None).unwrap();
    assert!(image.symbol("handler").is_some());
    assert_eq!(image.symbol_available("handler"), Some(16));
    assert_eq!(image.symbol_available("helper"), Some(8));
    assert!(image.mapped_bytes() >= 16);
    assert!(image.symbol("missing").is_none());
    assert_eq!(image.symbol_available("missing"), None);
}

#[test]
fn load_bytes_rejects_non_empty_writable_data_and_bss_sections() {
    let runtime = ResourceAccount::runtime(Resources {
        bytes: 64 * 1024 * 1024,
        ..Resources::default()
    });

    let mut data_obj = host_object();
    let text = data_obj.section_id(StandardSection::Text);
    data_obj.append_section_data(text, &[0u8; 16], 4);
    data_obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    let data = data_obj.section_id(StandardSection::Data);
    data_obj.append_section_data(data, &[1, 2, 3, 4], 4);
    let data_bytes = data_obj.write().unwrap();

    let data_err = LoadedCodeImage::load_bytes(&data_bytes, Some(&runtime))
        .err()
        .unwrap();
    assert!(data_err.contains("writable section"), "{data_err}");
    assert!(data_err.contains("Data"), "{data_err}");
    assert!(
        data_err.contains(".data") || data_err.contains("__data"),
        "{data_err}"
    );
    assert_eq!(runtime.used().bytes, 0);

    let mut bss_obj = host_object();
    let text = bss_obj.section_id(StandardSection::Text);
    bss_obj.append_section_data(text, &[0u8; 16], 4);
    bss_obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    let bss = bss_obj.section_id(StandardSection::UninitializedData);
    bss_obj.append_section_bss(bss, 16, 8);
    let bss_bytes = bss_obj.write().unwrap();

    let bss_err = LoadedCodeImage::load_bytes(&bss_bytes, Some(&runtime))
        .err()
        .unwrap();
    assert!(bss_err.contains("writable section"), "{bss_err}");
    assert!(bss_err.contains("UninitializedData"), "{bss_err}");
    assert!(
        bss_err.contains(".bss") || bss_err.contains("__bss"),
        "{bss_err}"
    );
    assert_eq!(runtime.used().bytes, 0);
}

#[test]
fn load_bytes_skips_zero_length_writable_sections_and_loads_readonly_sections() {
    let runtime = ResourceAccount::runtime(Resources {
        bytes: 64 * 1024 * 1024,
        ..Resources::default()
    });

    let mut obj = host_object();
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 16], 4);
    let handler_sym = obj.add_symbol(text_symbol(b"handler", text, 0, 8));

    // Zero-length writable sections are harmless and skipped.
    let _empty_data = obj.section_id(StandardSection::Data);
    let _empty_bss = obj.section_id(StandardSection::UninitializedData);

    // Read-only constant data, string, and relocatable read-only data all load into RO pages.
    let rodata = obj.section_id(StandardSection::ReadOnlyData);
    let rodata_off = obj.append_section_data(rodata, &[0x11, 0x22, 0x33, 0x44], 4);
    obj.add_symbol(data_symbol(b"const_bytes", rodata, rodata_off, 4));

    let rostr = obj.section_id(StandardSection::ReadOnlyString);
    let rostr_off = obj.append_section_data(rostr, b"wings\0", 1);
    obj.add_symbol(data_symbol(b"const_str", rostr, rostr_off, 6));

    let relro = obj.section_id(StandardSection::ReadOnlyDataWithRel);
    let relro_off = obj.append_section_data(relro, &[0u8; 8], 8);
    obj.add_symbol(data_symbol(b"relro_ptr", relro, relro_off, 8));
    obj.add_relocation(
        relro,
        Relocation {
            offset: relro_off,
            symbol: handler_sym,
            addend: 0,
            flags: absolute_flags(),
        },
    )
    .unwrap();

    let bytes = obj.write().unwrap();
    let image = LoadedCodeImage::load_bytes(&bytes, Some(&runtime)).unwrap();
    assert_eq!(runtime.used().bytes, image.mapped_bytes());

    let handler = image.symbol("handler").unwrap();
    let const_bytes = image.symbol("const_bytes").unwrap();
    let const_str = image.symbol("const_str").unwrap();
    let relro_ptr = image.symbol("relro_ptr").unwrap();

    // SAFETY: Symbols point into valid mapped RO pages with at least the requested byte counts.
    unsafe {
        assert_eq!(
            std::slice::from_raw_parts(const_bytes, 4),
            &[0x11, 0x22, 0x33, 0x44]
        );
        assert_eq!(std::slice::from_raw_parts(const_str, 6), b"wings\0");
        let relocated = relro_ptr.cast::<u64>().read_unaligned() as usize;
        assert_eq!(relocated, handler as usize);
    }

    drop(image);
    assert_eq!(runtime.used().bytes, 0);
}

#[test]
fn load_bytes_refunds_runtime_charge_on_post_reservation_failure() {
    let runtime = ResourceAccount::runtime(Resources {
        bytes: 64 * 1024 * 1024,
        ..Resources::default()
    });
    let mut obj = host_object();
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 8], 4);
    obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    let bytes = obj.write().unwrap();

    let err = LoadedCodeImage::load_bytes(&bytes, Some(&runtime))
        .err()
        .unwrap();
    assert!(err.contains("duplicate global module symbol"), "{err}");
    assert_eq!(runtime.used().bytes, 0);
}

#[test]
fn classify_sections_enforces_immutability_for_elf_and_macho_objects() {
    for (format, arch) in [
        (BinaryFormat::Elf, Architecture::X86_64),
        (BinaryFormat::Elf, Architecture::Aarch64),
        (BinaryFormat::MachO, Architecture::Aarch64),
        (BinaryFormat::MachO, Architecture::X86_64),
    ] {
        // 1. Valid text + rodata + rostr + relro + empty data/bss.
        let mut ok_obj = Object::new(format, arch, Endianness::Little);
        let text = ok_obj.section_id(StandardSection::Text);
        ok_obj.append_section_data(text, &[0u8; 16], 4);
        let rodata = ok_obj.section_id(StandardSection::ReadOnlyData);
        ok_obj.append_section_data(rodata, &[1, 2, 3, 4], 4);
        let rostr = ok_obj.section_id(StandardSection::ReadOnlyString);
        ok_obj.append_section_data(rostr, b"ok\0", 1);
        let relro = ok_obj.section_id(StandardSection::ReadOnlyDataWithRel);
        ok_obj.append_section_data(relro, &[0u8; 8], 8);
        let extra_relro = if format == BinaryFormat::Elf {
            let sec = ok_obj.add_section(
                Vec::new(),
                b".data.rel.ro.local".to_vec(),
                object::SectionKind::Data,
            );
            ok_obj.append_section_data(sec, &[0u8; 8], 8);
            1
        } else {
            let sec = ok_obj.add_section(
                b"__DATA_CONST".to_vec(),
                b"__const".to_vec(),
                object::SectionKind::ReadOnlyData,
            );
            ok_obj.append_section_data(sec, &[0u8; 8], 8);
            1
        };
        let _empty_data = ok_obj.section_id(StandardSection::Data);
        let _empty_bss = ok_obj.section_id(StandardSection::UninitializedData);
        let bytes = ok_obj.write().unwrap();
        let parsed = object::File::parse(&bytes[..]).unwrap();
        let (texts, ros) = classify_sections(&parsed).unwrap();
        assert_eq!(texts.len(), 1, "{format:?}/{arch:?}");
        // Note: on ELF, `object::write` merges ReadOnlyData + ReadOnlyString into `.rodata`.
        let expected_ro = if format == BinaryFormat::Elf {
            2 + extra_relro
        } else {
            3 + extra_relro
        };
        assert_eq!(ros.len(), expected_ro, "{format:?}/{arch:?}");

        // 2. Non-empty writable Data rejected with section name and kind.
        let mut data_obj = Object::new(format, arch, Endianness::Little);
        let text = data_obj.section_id(StandardSection::Text);
        data_obj.append_section_data(text, &[0u8; 16], 4);
        let data = data_obj.section_id(StandardSection::Data);
        data_obj.append_section_data(data, &[42u8; 4], 4);
        let bytes = data_obj.write().unwrap();
        let parsed = object::File::parse(&bytes[..]).unwrap();
        let err = classify_sections(&parsed).err().unwrap();
        assert!(err.contains("Data"), "{format:?}/{arch:?}: {err}");
        let expected_data_name = if format == BinaryFormat::Elf {
            ".data"
        } else {
            "__data"
        };
        assert!(
            err.contains(expected_data_name),
            "{format:?}/{arch:?}: {err}"
        );

        // 3. Non-empty UninitializedData (BSS) rejected with section name and kind.
        let mut bss_obj = Object::new(format, arch, Endianness::Little);
        let text = bss_obj.section_id(StandardSection::Text);
        bss_obj.append_section_data(text, &[0u8; 16], 4);
        let bss = bss_obj.section_id(StandardSection::UninitializedData);
        bss_obj.append_section_bss(bss, 8, 8);
        let bytes = bss_obj.write().unwrap();
        let parsed = object::File::parse(&bytes[..]).unwrap();
        let err = classify_sections(&parsed).err().unwrap();
        assert!(
            err.contains("UninitializedData"),
            "{format:?}/{arch:?}: {err}"
        );
        let expected_bss_name = if format == BinaryFormat::Elf {
            ".bss"
        } else {
            "__bss"
        };
        assert!(
            err.contains(expected_bss_name),
            "{format:?}/{arch:?}: {err}"
        );
    }
}

#[test]
fn load_bytes_rejects_objects_without_a_text_section() {
    let mut obj = host_object();
    let data = obj.section_id(StandardSection::ReadOnlyData);
    obj.append_section_data(data, &[1, 2, 3, 4], 4);
    let bytes = obj.write().unwrap();
    let error = LoadedCodeImage::load_bytes(&bytes, None).err().unwrap();
    assert!(error.contains("no executable text section"), "{error}");
}

#[test]
fn load_bytes_rejects_duplicate_global_symbols() {
    let mut obj = host_object();
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 8], 4);
    obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    let bytes = obj.write().unwrap();
    let error = LoadedCodeImage::load_bytes(&bytes, None).err().unwrap();
    assert!(error.contains("duplicate global module symbol"), "{error}");
}

#[test]
fn load_bytes_rejects_unsupported_external_symbols() {
    let mut obj = host_object();
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 16], 4);
    let ext = obj.add_symbol(undefined_symbol(b"not_a_builtin"));
    obj.add_relocation(
        text,
        Relocation {
            offset: 0,
            symbol: ext,
            addend: 0,
            flags: absolute_flags(),
        },
    )
    .unwrap();
    let bytes = obj.write().unwrap();
    let error = LoadedCodeImage::load_bytes(&bytes, None).err().unwrap();
    assert!(error.contains("unsupported external symbol"), "{error}");
}

#[test]
fn load_bytes_resolves_builtin_external_symbols() {
    let mut obj = host_object();
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0u8; 16], 4);
    obj.add_symbol(text_symbol(b"handler", text, 0, 8));
    let ext = obj.add_symbol(undefined_symbol(b"memcpy"));
    obj.add_relocation(
        text,
        Relocation {
            offset: 8,
            symbol: ext,
            addend: 0,
            flags: absolute_flags(),
        },
    )
    .unwrap();
    let bytes = obj.write().unwrap();

    let image = LoadedCodeImage::load_bytes(&bytes, None).unwrap();
    let handler = image.symbol("handler").unwrap();
    // SAFETY: `text` has 16 mapped bytes with `handler` at offset 0, so `[8..16]` is readable.
    let target = unsafe { handler.add(8).cast::<u64>().read_unaligned() };
    assert_eq!(target as usize, libc::memcpy as *const () as usize);
}

#[test]
fn load_bytes_rejects_malformed_and_oversized_objects() {
    assert!(LoadedCodeImage::load_bytes(&[], None).is_err());
    assert!(LoadedCodeImage::load_bytes(b"not an object", None).is_err());
    let oversized = vec![0u8; usize::try_from(MAX_LIBRARY_BYTES).unwrap() + 1];
    let error = LoadedCodeImage::load_bytes(&oversized, None).err().unwrap();
    assert!(error.contains("exceeds 64 MiB"), "{error}");
}

#[test]
fn load_reads_a_module_object_from_disk() {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let bytes = minimal_object();
    let path = std::env::temp_dir().join(format!(
        "wings-module-image-{}-{}.o",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, &bytes).unwrap();

    let image = LoadedCodeImage::load(&path, bytes.len() as u64, None).unwrap();
    assert!(image.symbol("handler").is_some());
    assert!(LoadedCodeImage::load(&path, MAX_LIBRARY_BYTES + 1, None).is_err());
    assert!(LoadedCodeImage::load(&path, 1, None).is_err());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn helper_layout_and_symbol_utilities_cover_edges() {
    if cfg!(target_os = "macos") {
        assert_eq!(strip_symbol_prefix("_handler"), "handler");
        assert_eq!(strip_symbol_prefix("handler"), "handler");
    } else {
        assert_eq!(strip_symbol_prefix("_handler"), "_handler");
    }

    assert_eq!(
        resolve_builtin_external("memcpy").unwrap(),
        libc::memcpy as *const () as usize
    );
    assert_eq!(
        resolve_builtin_external("memmove").unwrap(),
        libc::memmove as *const () as usize
    );
    assert_eq!(
        resolve_builtin_external("memset").unwrap(),
        libc::memset as *const () as usize
    );
    assert_eq!(
        resolve_builtin_external("memcmp").unwrap(),
        libc::memcmp as *const () as usize
    );
    assert_eq!(
        resolve_builtin_external("bcmp").unwrap(),
        libc::memcmp as *const () as usize
    );
    assert!(resolve_builtin_external("unknown_symbol").is_err());

    assert_eq!(section_align(0).unwrap(), 1);
    assert_eq!(section_align(4).unwrap(), 4);
    assert_eq!(section_align(65536).unwrap(), 65536);
    assert!(section_align(65537).is_err());
    assert!(section_align(1 << 20).is_err());

    assert_eq!(align_up(0, 16).unwrap(), 0);
    assert_eq!(align_up(1, 16).unwrap(), 16);
    assert_eq!(align_up(16, 16).unwrap(), 16);
    assert_eq!(align_up(17, 8).unwrap(), 24);
    assert!(align_up(usize::MAX, 16).is_err());
}

#[cfg(target_arch = "aarch64")]
mod aarch64_relocation_tests {
    use super::super::reloc::{
        MachoReloc, PatchSite, apply_aarch64_elf, apply_aarch64_macho, is_got_relocation,
        patch_aarch64_adrp, patch_aarch64_branch26, patch_aarch64_pageoff12, patch_width,
    };
    use object::RelocationFlags;

    #[test]
    fn aarch64_macho_widths_and_got_classification_cover_remaining_types() {
        use object::macho::*;

        for r_type in [
            ARM64_RELOC_BRANCH26,
            ARM64_RELOC_PAGE21,
            ARM64_RELOC_PAGEOFF12,
            ARM64_RELOC_GOT_LOAD_PAGE21,
            ARM64_RELOC_GOT_LOAD_PAGEOFF12,
            ARM64_RELOC_POINTER_TO_GOT,
        ] {
            assert_eq!(
                patch_width(RelocationFlags::MachO {
                    r_type,
                    r_pcrel: true,
                    r_length: 2
                })
                .unwrap(),
                4
            );
        }
        assert_eq!(
            patch_width(RelocationFlags::MachO {
                r_type: ARM64_RELOC_UNSIGNED,
                r_pcrel: false,
                r_length: 3
            })
            .unwrap(),
            8
        );
        assert!(
            patch_width(RelocationFlags::MachO {
                r_type: ARM64_RELOC_UNSIGNED,
                r_pcrel: false,
                r_length: 2
            })
            .is_err()
        );
        assert!(
            patch_width(RelocationFlags::MachO {
                r_type: 77,
                r_pcrel: false,
                r_length: 2
            })
            .is_err()
        );
        assert!(
            patch_width(RelocationFlags::Generic {
                kind: object::RelocationKind::Absolute,
                encoding: object::RelocationEncoding::Generic,
                size: 64
            })
            .is_err()
        );

        for r_type in [
            ARM64_RELOC_GOT_LOAD_PAGE21,
            ARM64_RELOC_GOT_LOAD_PAGEOFF12,
            ARM64_RELOC_POINTER_TO_GOT,
        ] {
            assert!(is_got_relocation(RelocationFlags::MachO {
                r_type,
                r_pcrel: false,
                r_length: 2
            }));
        }
        assert!(!is_got_relocation(RelocationFlags::MachO {
            r_type: ARM64_RELOC_BRANCH26,
            r_pcrel: true,
            r_length: 2
        }));
        for r_type in [
            object::elf::R_AARCH64_ADR_GOT_PAGE,
            object::elf::R_AARCH64_LD64_GOT_LO12_NC,
        ] {
            assert!(is_got_relocation(RelocationFlags::Elf { r_type }));
        }
        assert!(!is_got_relocation(RelocationFlags::Elf {
            r_type: object::elf::R_AARCH64_CALL26
        }));
        assert!(!is_got_relocation(RelocationFlags::Generic {
            kind: object::RelocationKind::Absolute,
            encoding: object::RelocationEncoding::Generic,
            size: 64
        }));
    }

    #[test]
    fn aarch64_veneer_encodes_ldr_branch_and_target() {
        use super::super::reloc::emit_veneer;

        let mut slot = [0u8; 16];
        emit_veneer(slot.as_mut_ptr(), 0x1122_3344_5566_7788).unwrap();
        assert_eq!(
            u32::from_ne_bytes(slot[0..4].try_into().unwrap()),
            0x5800_0050
        );
        assert_eq!(
            u32::from_ne_bytes(slot[4..8].try_into().unwrap()),
            0xD61F_0200
        );
        assert_eq!(
            u64::from_ne_bytes(slot[8..16].try_into().unwrap()),
            0x1122_3344_5566_7788
        );
    }

    #[test]
    fn aarch64_branch_adrp_and_pageoff_patchers_cover_bounds_and_shifts() {
        let mut buf = [0u8; 8];
        let ptr = buf.as_mut_ptr();
        // SAFETY: `buf` holds 8 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { ptr.cast::<u32>().write_unaligned(0x9400_0000) };
        patch_aarch64_branch26(ptr, 0x1000, 0x1008, 0).unwrap();
        assert_eq!(
            u32::from_ne_bytes(buf[0..4].try_into().unwrap()),
            0x9400_0002
        );
        assert!(patch_aarch64_branch26(ptr, 0x1000, 0x1002, 0).is_err());
        assert!(patch_aarch64_branch26(ptr, 0x1000, 0x1000 + (1 << 27), 0).is_err());

        let mut buf = [0u8; 4];
        let ptr = buf.as_mut_ptr();
        // SAFETY: `buf` holds 4 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { ptr.cast::<u32>().write_unaligned(0x9000_0000) };
        patch_aarch64_adrp(ptr, 0x1_0000, 0x1_1000, 0).unwrap();
        assert_eq!(u32::from_ne_bytes(buf), 0xB000_0000);
        assert!(patch_aarch64_adrp(ptr, 0, 1 << 33, 0).is_err());

        let mut buf = [0u8; 4];
        let ptr = buf.as_mut_ptr();
        // SAFETY: `buf` holds 4 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { ptr.cast::<u32>().write_unaligned(0x1100_0000) };
        patch_aarch64_pageoff12(ptr, 0x1234, 0).unwrap();
        assert_eq!(u32::from_ne_bytes(buf), 0x1108_D000);

        let mut buf = [0u8; 4];
        let ptr = buf.as_mut_ptr();
        // SAFETY: `buf` holds 4 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { ptr.cast::<u32>().write_unaligned(0xF940_0000) };
        patch_aarch64_pageoff12(ptr, 0x1230, 0).unwrap();
        assert_eq!(u32::from_ne_bytes(buf), 0xF941_1800);
        assert!(patch_aarch64_pageoff12(ptr, 0x1234, 0).is_err());

        let mut buf = [0u8; 4];
        let ptr = buf.as_mut_ptr();
        // SAFETY: `buf` holds 4 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { ptr.cast::<u32>().write_unaligned(0x3D80_0000) };
        patch_aarch64_pageoff12(ptr, 0x1030, 0).unwrap();
        assert_eq!(u32::from_ne_bytes(buf), 0x3D80_0C00);

        let mut buf = [0u8; 4];
        assert!(patch_aarch64_pageoff12(buf.as_mut_ptr(), 0, 0).is_err());
    }

    #[test]
    fn aarch64_macho_apply_covers_every_relocation_form() {
        use object::macho::*;

        fn u32_at(buf: &[u8]) -> u32 {
            u32::from_ne_bytes(buf[0..4].try_into().unwrap())
        }

        let macho = |r_type, r_length, addend, has_implicit| MachoReloc {
            r_type,
            r_length,
            addend,
            has_implicit,
        };
        let site = |buf: &mut [u8; 16], addr, target_addr, got_slot_addr, veneer_addr| PatchSite {
            ptr: buf.as_mut_ptr(),
            addr,
            target_addr,
            got_slot_addr,
            veneer_addr,
        };

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9400_0000) };
        apply_aarch64_macho(
            site(&mut buf, 0x1000, 0x9999, None, Some(0x1004)),
            macho(ARM64_RELOC_BRANCH26, 2, 0, false),
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0x9400_0001);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9000_0000) };
        apply_aarch64_macho(
            site(&mut buf, 0x1_0000, 0x1_1000, None, None),
            macho(ARM64_RELOC_PAGE21, 2, 0, false),
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0xB000_0000);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x1100_0000) };
        apply_aarch64_macho(
            site(&mut buf, 0x1000, 0x1234, None, None),
            macho(ARM64_RELOC_PAGEOFF12, 2, 0, false),
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0x1108_D000);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9000_0000) };
        assert!(
            apply_aarch64_macho(
                site(&mut buf, 0x1_0000, 0, None, None),
                macho(ARM64_RELOC_GOT_LOAD_PAGE21, 2, 0, false),
            )
            .is_err()
        );
        apply_aarch64_macho(
            site(&mut buf, 0x1_0000, 0, Some(0x1_1000), None),
            macho(ARM64_RELOC_GOT_LOAD_PAGE21, 2, 0, false),
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0xB000_0000);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x1100_0000) };
        assert!(
            apply_aarch64_macho(
                site(&mut buf, 0x1000, 0, None, None),
                macho(ARM64_RELOC_GOT_LOAD_PAGEOFF12, 2, 0, false),
            )
            .is_err()
        );
        apply_aarch64_macho(
            site(&mut buf, 0x1000, 0, Some(0x1234), None),
            macho(ARM64_RELOC_GOT_LOAD_PAGEOFF12, 2, 0, false),
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0x1108_D000);

        let mut buf = [0u8; 16];
        assert!(
            apply_aarch64_macho(
                site(&mut buf, 0x1000, 0, None, None),
                macho(ARM64_RELOC_POINTER_TO_GOT, 2, 0, false),
            )
            .is_err()
        );
        apply_aarch64_macho(
            site(&mut buf, 0x1000, 0, Some(0x1010), None),
            macho(ARM64_RELOC_POINTER_TO_GOT, 2, 0, false),
        )
        .unwrap();
        assert_eq!(i32::from_ne_bytes(buf[0..4].try_into().unwrap()), 0x10);
        assert!(
            apply_aarch64_macho(
                site(&mut buf, 0x1000, 0, Some(0x1_0000_0000), None),
                macho(ARM64_RELOC_POINTER_TO_GOT, 2, 0, false),
            )
            .is_err()
        );

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 8-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<i64>().write_unaligned(5) };
        apply_aarch64_macho(
            site(&mut buf, 0, 100, None, None),
            macho(ARM64_RELOC_UNSIGNED, 3, 3, true),
        )
        .unwrap();
        assert_eq!(u64::from_ne_bytes(buf[0..8].try_into().unwrap()), 108);
        apply_aarch64_macho(
            site(&mut buf, 0, 100, None, None),
            macho(ARM64_RELOC_UNSIGNED, 3, 3, false),
        )
        .unwrap();
        assert_eq!(u64::from_ne_bytes(buf[0..8].try_into().unwrap()), 103);
        assert!(
            apply_aarch64_macho(
                site(&mut buf, 0, 100, None, None),
                macho(ARM64_RELOC_UNSIGNED, 2, 0, false),
            )
            .is_err()
        );

        assert!(
            apply_aarch64_macho(site(&mut buf, 0, 0, None, None), macho(99, 2, 0, false)).is_err()
        );
    }

    #[test]
    fn aarch64_elf_apply_covers_every_relocation_form() {
        use object::elf::*;

        fn u32_at(buf: &[u8]) -> u32 {
            u32::from_ne_bytes(buf[0..4].try_into().unwrap())
        }

        for r_type in [R_AARCH64_CALL26, R_AARCH64_JUMP26] {
            let mut buf = [0u8; 16];
            // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
            unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9400_0000) };
            apply_aarch64_elf(
                buf.as_mut_ptr(),
                0x1000,
                0x9999,
                None,
                Some(0x1004),
                r_type,
                0,
            )
            .unwrap();
            assert_eq!(u32_at(&buf), 0x9400_0001);
        }

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9000_0000) };
        apply_aarch64_elf(
            buf.as_mut_ptr(),
            0x1_0000,
            0x1_1000,
            None,
            None,
            R_AARCH64_ADR_PREL_PG_HI21,
            0,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0xB000_0000);

        for r_type in [
            R_AARCH64_ADD_ABS_LO12_NC,
            R_AARCH64_LDST8_ABS_LO12_NC,
            R_AARCH64_LDST16_ABS_LO12_NC,
            R_AARCH64_LDST32_ABS_LO12_NC,
            R_AARCH64_LDST64_ABS_LO12_NC,
            R_AARCH64_LDST128_ABS_LO12_NC,
        ] {
            let mut buf = [0u8; 16];
            // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
            unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x1100_0000) };
            apply_aarch64_elf(buf.as_mut_ptr(), 0x1000, 0x1234, None, None, r_type, 0).unwrap();
            assert_eq!(u32_at(&buf), 0x1108_D000);
        }

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9000_0000) };
        assert!(
            apply_aarch64_elf(
                buf.as_mut_ptr(),
                0x1_0000,
                0,
                None,
                None,
                R_AARCH64_ADR_GOT_PAGE,
                0
            )
            .is_err()
        );
        apply_aarch64_elf(
            buf.as_mut_ptr(),
            0x1_0000,
            0,
            Some(0x1_1000),
            None,
            R_AARCH64_ADR_GOT_PAGE,
            0,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0xB000_0000);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x1100_0000) };
        assert!(
            apply_aarch64_elf(
                buf.as_mut_ptr(),
                0x1000,
                0,
                None,
                None,
                R_AARCH64_LD64_GOT_LO12_NC,
                0
            )
            .is_err()
        );
        apply_aarch64_elf(
            buf.as_mut_ptr(),
            0x1000,
            0,
            Some(0x1234),
            None,
            R_AARCH64_LD64_GOT_LO12_NC,
            0,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0x1108_D000);

        let mut buf = [0u8; 16];
        apply_aarch64_elf(buf.as_mut_ptr(), 0, 0x1234, None, None, R_AARCH64_ABS64, 3).unwrap();
        assert_eq!(u64::from_ne_bytes(buf[0..8].try_into().unwrap()), 0x1237);

        let mut buf = [0u8; 16];
        apply_aarch64_elf(
            buf.as_mut_ptr(),
            0x1000,
            0x2000,
            None,
            None,
            R_AARCH64_PREL32,
            0,
        )
        .unwrap();
        assert_eq!(i32::from_ne_bytes(buf[0..4].try_into().unwrap()), 0x1000);

        let mut buf = [0u8; 16];
        apply_aarch64_elf(
            buf.as_mut_ptr(),
            0x1000,
            0x2000,
            None,
            None,
            R_AARCH64_PREL64,
            0,
        )
        .unwrap();
        assert_eq!(i64::from_ne_bytes(buf[0..8].try_into().unwrap()), 0x1000);

        assert!(apply_aarch64_elf(buf.as_mut_ptr(), 0, 0, None, None, 999, 0).is_err());
    }
}
