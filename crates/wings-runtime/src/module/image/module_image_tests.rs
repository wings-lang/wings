use super::{
    LoadedCodeImage, align_up, resolve_builtin_external, section_align, strip_symbol_prefix,
};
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
        apply_aarch64_elf, apply_aarch64_macho, is_got_relocation, patch_aarch64_adrp,
        patch_aarch64_branch26, patch_aarch64_pageoff12, patch_width,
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

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9400_0000) };
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0x1000,
            0x9999,
            None,
            Some(0x1004),
            ARM64_RELOC_BRANCH26,
            2,
            0,
            false,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0x9400_0001);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9000_0000) };
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0x1_0000,
            0x1_1000,
            None,
            None,
            ARM64_RELOC_PAGE21,
            2,
            0,
            false,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0xB000_0000);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x1100_0000) };
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0x1000,
            0x1234,
            None,
            None,
            ARM64_RELOC_PAGEOFF12,
            2,
            0,
            false,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0x1108_D000);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x9000_0000) };
        assert!(
            apply_aarch64_macho(
                buf.as_mut_ptr(),
                0x1_0000,
                0,
                None,
                None,
                ARM64_RELOC_GOT_LOAD_PAGE21,
                2,
                0,
                false
            )
            .is_err()
        );
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0x1_0000,
            0,
            Some(0x1_1000),
            None,
            ARM64_RELOC_GOT_LOAD_PAGE21,
            2,
            0,
            false,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0xB000_0000);

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 4-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<u32>().write_unaligned(0x1100_0000) };
        assert!(
            apply_aarch64_macho(
                buf.as_mut_ptr(),
                0x1000,
                0,
                None,
                None,
                ARM64_RELOC_GOT_LOAD_PAGEOFF12,
                2,
                0,
                false
            )
            .is_err()
        );
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0x1000,
            0,
            Some(0x1234),
            None,
            ARM64_RELOC_GOT_LOAD_PAGEOFF12,
            2,
            0,
            false,
        )
        .unwrap();
        assert_eq!(u32_at(&buf), 0x1108_D000);

        let mut buf = [0u8; 16];
        assert!(
            apply_aarch64_macho(
                buf.as_mut_ptr(),
                0x1000,
                0,
                None,
                None,
                ARM64_RELOC_POINTER_TO_GOT,
                2,
                0,
                false
            )
            .is_err()
        );
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0x1000,
            0,
            Some(0x1010),
            None,
            ARM64_RELOC_POINTER_TO_GOT,
            2,
            0,
            false,
        )
        .unwrap();
        assert_eq!(i32::from_ne_bytes(buf[0..4].try_into().unwrap()), 0x10);
        assert!(
            apply_aarch64_macho(
                buf.as_mut_ptr(),
                0x1000,
                0,
                Some(0x1_0000_0000),
                None,
                ARM64_RELOC_POINTER_TO_GOT,
                2,
                0,
                false
            )
            .is_err()
        );

        let mut buf = [0u8; 16];
        // SAFETY: `buf` holds 16 writable bytes; unaligned 8-byte write is in bounds.
        unsafe { buf.as_mut_ptr().cast::<i64>().write_unaligned(5) };
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0,
            100,
            None,
            None,
            ARM64_RELOC_UNSIGNED,
            3,
            3,
            true,
        )
        .unwrap();
        assert_eq!(u64::from_ne_bytes(buf[0..8].try_into().unwrap()), 108);
        apply_aarch64_macho(
            buf.as_mut_ptr(),
            0,
            100,
            None,
            None,
            ARM64_RELOC_UNSIGNED,
            3,
            3,
            false,
        )
        .unwrap();
        assert_eq!(u64::from_ne_bytes(buf[0..8].try_into().unwrap()), 103);
        assert!(
            apply_aarch64_macho(
                buf.as_mut_ptr(),
                0,
                100,
                None,
                None,
                ARM64_RELOC_UNSIGNED,
                2,
                0,
                false
            )
            .is_err()
        );

        assert!(apply_aarch64_macho(buf.as_mut_ptr(), 0, 0, None, None, 99, 2, 0, false).is_err());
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
