//! Linux `bzImage` and Android `boot.img` loader for `zubero-vmm`.

use crate::VmmError;
use zubero_android::{BootImageHeader, BzImageInfo};
use zubero_arch::x86_64;
use zubero_mem::{GuestMemoryMap, PAGE_SIZE};

/// Summary of a loaded kernel + optional initrd ready for vCPU entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedKernel {
    pub format: &'static str,
    pub kernel_addr: u64,
    pub kernel_size: usize,
    pub initrd_addr: u64,
    pub initrd_size: usize,
    pub zero_page_addr: u64,
    pub pml4_addr: u64,
    pub gdt_addr: u64,
}

fn align_up(value: u64, align: u64) -> u64 {
    value.div_ceil(align) * align
}

/// Load a Linux `bzImage` or Android `boot.img` (v0–v4) plus optional initrd into `mem`,
/// writing `cmdline`, `boot_params`, `E820`, `GDT`, and 4-level identity-mapped page tables.
pub fn load_x86_64_kernel(
    mem: &mut GuestMemoryMap,
    ram_bytes: u64,
    kernel_bytes: &[u8],
    initrd_bytes: Option<&[u8]>,
    cmdline: &str,
) -> Result<LoadedKernel, VmmError> {
    load_x86_64_kernel_with_bootconfig(mem, ram_bytes, kernel_bytes, initrd_bytes, cmdline, None)
}

/// Same as `load_x86_64_kernel`, optionally appending an encoded Android `bootconfig` trailer
/// to `initrd` and ensuring `bootconfig` is present on the kernel command line.
pub fn load_x86_64_kernel_with_bootconfig(
    mem: &mut GuestMemoryMap,
    ram_bytes: u64,
    kernel_bytes: &[u8],
    initrd_bytes: Option<&[u8]>,
    cmdline: &str,
    bootconfig: Option<&[u8]>,
) -> Result<LoadedKernel, VmmError> {
    let mut bz_header_src: Option<&[u8]> = None;
    let (format, payload, embedded_initrd): (&'static str, &[u8], Option<&[u8]>) =
        if let Ok(hdr) = BootImageHeader::parse(kernel_bytes) {
            let (k, r) = hdr
                .extract_payloads(kernel_bytes)
                .map_err(|e| VmmError::InvalidConfig(e.to_string()))?;
            let k_payload = if let Ok(info) = BzImageInfo::parse(k) {
                bz_header_src = Some(k);
                info.payload(k)
            } else {
                k
            };
            (
                "boot.img",
                k_payload,
                if r.is_empty() { None } else { Some(r) },
            )
        } else if let Ok(info) = BzImageInfo::parse(kernel_bytes) {
            bz_header_src = Some(kernel_bytes);
            ("bzImage", info.payload(kernel_bytes), None)
        } else {
            ("raw", kernel_bytes, None)
        };

    let kernel_addr = x86_64::layout::KERNEL_START;
    mem.write_bytes(kernel_addr, payload)?;

    let raw_initrd = initrd_bytes.or(embedded_initrd);
    let decompressed_initrd = match raw_initrd {
        Some(rd) if zubero_android::is_lz4_legacy_ramdisk(rd) => Some(
            zubero_android::decompress_lz4_legacy_ramdisk(rd)
                .map_err(|e| VmmError::InvalidConfig(format!("initrd: {e}")))?,
        ),
        _ => None,
    };
    let effective_initrd = decompressed_initrd.as_deref().or(raw_initrd);
    let has_bc = bootconfig.is_some_and(|bc| !bc.is_empty());
    let (initrd_addr, initrd_size) = if effective_initrd.is_some() || has_bc {
        let mut total = effective_initrd.map_or(0, <[u8]>::len);
        if let Some(bc) = bootconfig.filter(|b| !b.is_empty()) {
            total += bc.len();
        }
        // Place the initrd at the top of low guest RAM so the kernel decompressor
        // and early allocations cannot overlap it, matching standard x86 loaders.
        let low_limit = ram_bytes.min(x86_64::layout::PCI_MMIO_START);
        let min_addr = align_up(kernel_addr + payload.len() as u64, PAGE_SIZE as u64);
        let mut addr =
            (low_limit.saturating_sub(total as u64) / PAGE_SIZE as u64) * PAGE_SIZE as u64;
        if addr <= min_addr || addr + total as u64 > low_limit {
            addr = min_addr;
        }
        let mut off = 0usize;
        if let Some(rd) = effective_initrd {
            mem.write_bytes(addr + off as u64, rd)?;
            off += rd.len();
        }
        if let Some(bc) = bootconfig.filter(|b| !b.is_empty()) {
            mem.write_bytes(addr + off as u64, bc)?;
            off += bc.len();
        }
        (addr, off)
    } else {
        (0, 0)
    };

    let effective_cmdline = if has_bc && !cmdline.split_whitespace().any(|t| t == "bootconfig") {
        format!("{cmdline} bootconfig")
    } else {
        cmdline.to_string()
    };
    let cmd_bytes = effective_cmdline.as_bytes();
    if cmd_bytes.len() + 1 >= x86_64::layout::CMDLINE_MAX_SIZE {
        return Err(VmmError::InvalidConfig("cmdline exceeds 4 KiB".into()));
    }
    mem.write_bytes(x86_64::layout::CMDLINE_ADDR, cmd_bytes)?;
    mem.write_bytes(x86_64::layout::CMDLINE_ADDR + cmd_bytes.len() as u64, &[0])?;

    let e820 = x86_64::build_e820_map(ram_bytes);
    let mut bp = x86_64::build_boot_params(
        x86_64::layout::CMDLINE_ADDR,
        cmd_bytes.len() + 1,
        initrd_addr,
        initrd_size,
        &e820,
    );
    // For bzImage, preserve the kernel's own setup_header metadata before our overrides.
    if let Some(src) = bz_header_src {
        if src.len() >= 0x290 {
            let hdr_end = 0x202 + src[0x201] as usize;
            let copy_end = hdr_end.min(0x290).min(src.len());
            bp[0x1F1..copy_end].copy_from_slice(&src[0x1F1..copy_end]);
            // Re-apply VMM-owned boot fields.
            bp[0x210] = 0xFF; // type_of_loader = undefined/custom VMM
            bp[0x211] |= 0x81; // LOADED_HIGH | CAN_USE_HEAP
            bp[0x218..0x21C].copy_from_slice(&(initrd_addr as u32).to_le_bytes());
            bp[0x21C..0x220].copy_from_slice(&(initrd_size as u32).to_le_bytes());
            bp[0x228..0x22C].copy_from_slice(&(x86_64::layout::CMDLINE_ADDR as u32).to_le_bytes());
            bp[0x238..0x23C].copy_from_slice(&((cmd_bytes.len() + 1) as u32).to_le_bytes());
        }
    }
    mem.write_bytes(x86_64::layout::ZERO_PAGE_ADDR, &bp)?;

    // Install long-mode GDT and identity-mapped page tables (1 GiB, 2 MiB huge pages).
    let gdt = x86_64::build_long_mode_gdt();
    for (i, entry) in gdt.iter().enumerate() {
        mem.write_u64(x86_64::layout::GDT_ADDR + (i as u64) * 8, *entry)?;
    }
    let (pml4, pdpt, pd) =
        x86_64::build_identity_page_tables(x86_64::layout::PDPT_ADDR, x86_64::layout::PD_ADDR);
    for (base, table) in [
        (x86_64::layout::PML4_ADDR, &pml4),
        (x86_64::layout::PDPT_ADDR, &pdpt),
        (x86_64::layout::PD_ADDR, &pd),
    ] {
        for (i, entry) in table.iter().enumerate() {
            mem.write_u64(base + (i as u64) * 8, *entry)?;
        }
    }

    Ok(LoadedKernel {
        format,
        kernel_addr,
        kernel_size: payload.len(),
        initrd_addr,
        initrd_size,
        zero_page_addr: x86_64::layout::ZERO_PAGE_ADDR,
        pml4_addr: x86_64::layout::PML4_ADDR,
        gdt_addr: x86_64::layout::GDT_ADDR,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zubero_android::{BOOT_MAGIC, BZIMAGE_HDRS_MAGIC};
    use zubero_mem::GuestRegion;

    #[test]
    fn loads_bzimage_and_initrd_into_guest_ram() {
        let mut bz = vec![0u8; 4096];
        bz[0x1F1] = 2; // payload at 1536
        bz[0x202..0x206].copy_from_slice(&BZIMAGE_HDRS_MAGIC.to_le_bytes());
        bz[1536..1540].copy_from_slice(b"BZOK");

        let ram = 8 * 1024 * 1024;
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0, ram, true).unwrap())
            .unwrap();
        let loaded =
            load_x86_64_kernel(&mut mem, ram as u64, &bz, Some(b"INITRD"), "console=ttyS0")
                .unwrap();
        assert_eq!(loaded.format, "bzImage");
        let mut sig = [0u8; 4];
        mem.read_bytes(loaded.kernel_addr, &mut sig).unwrap();
        assert_eq!(&sig, b"BZOK");
        let mut rd = [0u8; 6];
        mem.read_bytes(loaded.initrd_addr, &mut rd).unwrap();
        assert_eq!(&rd, b"INITRD");
    }

    #[test]
    fn expands_legacy_lz4_ramdisk_frames_before_loading() {
        let mut bz = vec![0u8; 4096];
        bz[0x1F1] = 2;
        bz[0x202..0x206].copy_from_slice(&BZIMAGE_HDRS_MAGIC.to_le_bytes());

        let frame = |payload: &[u8]| {
            let mut block = Vec::new();
            block.push((payload.len() as u8) << 4);
            block.extend_from_slice(payload);
            let mut out = Vec::new();
            out.extend_from_slice(&zubero_android::LZ4_LEGACY_MAGIC.to_le_bytes());
            out.extend_from_slice(&(block.len() as u32).to_le_bytes());
            out.extend_from_slice(&block);
            out
        };
        let mut ramdisk = frame(b"INIT");
        ramdisk.extend_from_slice(&frame(b"RD!!"));

        let ram = 8 * 1024 * 1024;
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0, ram, true).unwrap())
            .unwrap();
        let loaded =
            load_x86_64_kernel(&mut mem, ram as u64, &bz, Some(&ramdisk), "console=ttyS0").unwrap();
        assert_eq!(loaded.initrd_size, 8);
        let mut rd = [0u8; 8];
        mem.read_bytes(loaded.initrd_addr, &mut rd).unwrap();
        assert_eq!(&rd, b"INITRD!!");
    }

    #[test]
    fn loads_android_boot_img_with_embedded_ramdisk() {
        let mut boot = vec![0u8; 4096 * 3];
        boot[0..8].copy_from_slice(BOOT_MAGIC);
        boot[8..12].copy_from_slice(&4u32.to_le_bytes());
        boot[12..16].copy_from_slice(&5u32.to_le_bytes());
        boot[40..44].copy_from_slice(&4u32.to_le_bytes());
        boot[4096..4100].copy_from_slice(b"GKIX");
        boot[8192..8197].copy_from_slice(b"RMDISK"[..5].as_ref());

        let ram = 8 * 1024 * 1024;
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0, ram, true).unwrap())
            .unwrap();
        let loaded = load_x86_64_kernel(
            &mut mem,
            ram as u64,
            &boot,
            None,
            "androidboot.hardware=zubero",
        )
        .unwrap();
        assert_eq!(loaded.format, "boot.img");
        assert_eq!(loaded.initrd_size, 5);
    }

    #[test]
    fn appends_bootconfig_trailer_and_cmdline_token() {
        let mut bz = vec![0u8; 4096];
        bz[0x1F1] = 2;
        bz[0x202..0x206].copy_from_slice(&BZIMAGE_HDRS_MAGIC.to_le_bytes());
        let bc = zubero_android::build_bootconfig(&[("androidboot.hardware", "zubero")]);

        let ram = 8 * 1024 * 1024;
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestRegion::new(0, ram, true).unwrap())
            .unwrap();
        let loaded = load_x86_64_kernel_with_bootconfig(
            &mut mem,
            ram as u64,
            &bz,
            Some(b"INITRD"),
            "console=ttyS0",
            Some(&bc),
        )
        .unwrap();
        assert_eq!(loaded.initrd_size, 6 + bc.len());
        let mut trailer = [0u8; 12];
        mem.read_bytes(
            loaded.initrd_addr + loaded.initrd_size as u64 - 12,
            &mut trailer,
        )
        .unwrap();
        assert_eq!(&trailer, b"#BOOTCONFIG\n");

        let mut cmd = [0u8; 32];
        mem.read_bytes(x86_64::layout::CMDLINE_ADDR, &mut cmd)
            .unwrap();
        let cmd_str = std::str::from_utf8(&cmd).unwrap();
        assert!(cmd_str.contains("bootconfig"));
    }
}
