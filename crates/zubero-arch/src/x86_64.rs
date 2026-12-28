//! `x86_64` guest memory layout, E820 map, Linux `boot_params`, and minimal ACPI tables.

/// Standard Linux/Cuttlefish guest physical layout constants.
pub mod layout {
    /// Base of low RAM (below PCI MMIO hole).
    pub const LOW_RAM_START: u64 = 0x0000_0000;
    /// Start of the 32-bit PCI MMIO hole (3 GiB).
    pub const PCI_MMIO_START: u64 = 0xC000_0000;
    /// High RAM start above 4 GiB.
    pub const HIGH_RAM_START: u64 = 0x1_0000_0000;
    /// Address of Linux zero-page (`boot_params`).
    pub const ZERO_PAGE_ADDR: u64 = 0x0000_7000;
    /// Address of kernel command line.
    pub const CMDLINE_ADDR: u64 = 0x0002_0000;
    /// Maximum command line length.
    pub const CMDLINE_MAX_SIZE: usize = 0x1000;
    /// Address where protected-mode / 64-bit kernel is loaded.
    pub const KERNEL_START: u64 = 0x0020_0000;
    /// Root System Description Pointer (RSDP) location in EBDA area.
    pub const ACPI_RSDP_ADDR: u64 = 0x000E_0000;
    /// Extended System Description Table (XSDT).
    pub const ACPI_XSDT_ADDR: u64 = 0x000E_1000;
    /// Fixed ACPI Description Table (FADT) including S3 metadata.
    pub const ACPI_FADT_ADDR: u64 = 0x000E_2000;
    /// Multiple APIC Description Table (MADT).
    pub const ACPI_MADT_ADDR: u64 = 0x000E_3000;
    /// Differentiated System Description Table (DSDT).
    pub const ACPI_DSDT_ADDR: u64 = 0x000E_4000;
    /// ACPI Power Management Timer I/O port (3.579545 MHz, 24-bit).
    pub const PM_TMR_PORT: u16 = 0xB008;
    /// Global Descriptor Table (GDT) for 64-bit long-mode entry.
    pub const GDT_ADDR: u64 = 0x0000_0500;
    /// Page Map Level 4 (PML4) for identity-mapped long mode.
    pub const PML4_ADDR: u64 = 0x0000_9000;
    /// Page Directory Pointer Table (PDPT).
    pub const PDPT_ADDR: u64 = 0x0000_A000;
    /// Page Directory (PD) using 2 MiB huge pages.
    pub const PD_ADDR: u64 = 0x0000_B000;
    /// Initial 64-bit bootstrap stack top.
    pub const BOOT_STACK_TOP: u64 = 0x0001_0000;
}

/// Control register flags for entering 64-bit IA-32e long mode.
pub mod regs {
    /// `CR0.PE | CR0.PG` (Protected Mode + Paging).
    pub const CR0_LONG_MODE: u64 = (1 << 0) | (1 << 31);
    /// `CR4.PAE` (Physical Address Extension).
    pub const CR4_PAE: u64 = 1 << 5;
    /// `IA32_EFER.LME | IA32_EFER.LMA` (Long Mode Enable + Active).
    pub const EFER_LONG_MODE: u64 = (1 << 8) | (1 << 10);
    /// 64-bit kernel code segment selector (GDT entry 1).
    pub const KERNEL_CS: u16 = 0x08;
    /// 64-bit kernel data segment selector (GDT entry 2).
    pub const KERNEL_DS: u16 = 0x10;
}

/// Build a minimal 3-entry 64-bit GDT (null, code64 `0x08`, data `0x10`).
pub fn build_long_mode_gdt() -> [u64; 3] {
    [
        0x0000_0000_0000_0000, // 0x00: null
        0x00AF_9A00_0000_FFFF, // 0x08: 64-bit code (L=1, P=1, DPL=0, exec/read)
        0x00CF_9200_0000_FFFF, // 0x10: data (P=1, DPL=0, read/write)
    ]
}

/// Build identity-mapped 4-level page tables (`PML4`, `PDPT`, `PD`) covering 1 GiB using 2 MiB pages.
pub fn build_identity_page_tables(
    pdpt_addr: u64,
    pd_addr: u64,
) -> ([u64; 512], [u64; 512], [u64; 512]) {
    let mut pml4 = [0u64; 512];
    let mut pdpt = [0u64; 512];
    let mut pd = [0u64; 512];
    // Present | Writable
    pml4[0] = pdpt_addr | 0x03;
    pdpt[0] = pd_addr | 0x03;
    // 512 * 2 MiB = 1 GiB identity mapping (Present | Writable | PageSize)
    for (i, entry) in pd.iter_mut().enumerate() {
        *entry = ((i as u64) * 0x0020_0000) | 0x83;
    }
    (pml4, pdpt, pd)
}

/// E820 memory region types.
pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;
pub const E820_ACPI: u32 = 3;

/// Linux `boot_params` setup header magic (`"HdrS"`).
pub const LINUX_HEADER_MAGIC: u32 = 0x5372_6448;
/// Linux zero-page size in bytes.
pub const ZERO_PAGE_SIZE: usize = 4096;

/// Single E820 memory map entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct E820Entry {
    pub addr: u64,
    pub size: u64,
    pub kind: u32,
}

impl E820Entry {
    /// Encode as the 20-byte packed Linux `boot_e820_entry`.
    pub fn to_bytes(self) -> [u8; 20] {
        let mut b = [0u8; 20];
        b[0..8].copy_from_slice(&self.addr.to_le_bytes());
        b[8..16].copy_from_slice(&self.size.to_le_bytes());
        b[16..20].copy_from_slice(&self.kind.to_le_bytes());
        b
    }
}

/// Build an E820 memory map for `ram_bytes` of guest RAM, splitting around the PCI MMIO hole.
pub fn build_e820_map(ram_bytes: u64) -> Vec<E820Entry> {
    let mut entries = Vec::new();
    // Conventional low memory (0..640 KiB)
    let low_usable = ram_bytes.min(0x0009_FC00);
    if low_usable > 0 {
        entries.push(E820Entry {
            addr: 0,
            size: low_usable,
            kind: E820_RAM,
        });
    }
    // Reserve EBDA / ACPI tables (0x9FC00..0x100000)
    entries.push(E820Entry {
        addr: 0x0009_FC00,
        size: 0x0006_0400,
        kind: E820_RESERVED,
    });
    if ram_bytes > 0x0010_0000 {
        let below_hole = ram_bytes.min(layout::PCI_MMIO_START) - 0x0010_0000;
        if below_hole > 0 {
            entries.push(E820Entry {
                addr: 0x0010_0000,
                size: below_hole,
                kind: E820_RAM,
            });
        }
    }
    if ram_bytes > layout::PCI_MMIO_START {
        let above_hole = ram_bytes - layout::PCI_MMIO_START;
        entries.push(E820Entry {
            addr: layout::HIGH_RAM_START,
            size: above_hole,
            kind: E820_RAM,
        });
    }
    entries
}

/// Build a 4096-byte Linux `boot_params` zero-page referencing cmdline, optional initrd, and E820.
pub fn build_boot_params(
    cmdline_addr: u64,
    cmdline_len: usize,
    initrd_addr: u64,
    initrd_size: usize,
    e820: &[E820Entry],
) -> [u8; ZERO_PAGE_SIZE] {
    let mut page = [0u8; ZERO_PAGE_SIZE];
    // e820_entries at offset 0x1E8
    let count = e820.len().min(128);
    page[0x1E8] = count as u8;
    // type_of_loader at offset 0x210 (0xFF = undefined/custom VMM)
    page[0x210] = 0xFF;
    // header magic "HdrS" at offset 0x202
    page[0x202..0x206].copy_from_slice(&LINUX_HEADER_MAGIC.to_le_bytes());
    // version 2.15 at offset 0x206
    page[0x206..0x208].copy_from_slice(&0x020Fu16.to_le_bytes());
    // loadflags at offset 0x211 (LOADED_HIGH | CAN_USE_HEAP)
    page[0x211] = 0x81;
    // ramdisk_image at 0x218, ramdisk_size at 0x21C
    page[0x218..0x21C].copy_from_slice(&(initrd_addr as u32).to_le_bytes());
    page[0x21C..0x220].copy_from_slice(&(initrd_size as u32).to_le_bytes());
    // cmd_line_ptr at 0x228, cmdline_size at 0x238
    page[0x228..0x22C].copy_from_slice(&(cmdline_addr as u32).to_le_bytes());
    page[0x238..0x23C].copy_from_slice(&(cmdline_len as u32).to_le_bytes());
    // e820_table at offset 0x2D0
    for (i, entry) in e820.iter().take(count).enumerate() {
        let off = 0x2D0 + i * 20;
        page[off..off + 20].copy_from_slice(&entry.to_bytes());
    }
    page
}

/// Compute ACPI 8-bit additive checksum (sum of all bytes mod 256 == 0).
pub fn acpi_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

/// Build an ACPI 2.0 RSDP (36 bytes) pointing at `xsdt_addr`.
pub fn build_acpi_rsdp(xsdt_addr: u64) -> [u8; 36] {
    let mut rsdp = [0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"ZUBERO");
    rsdp[15] = 2; // Revision 2 (ACPI 2.0+)
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
    rsdp[8] = acpi_checksum(&rsdp[0..20]);
    rsdp[32] = acpi_checksum(&rsdp[0..36]);
    rsdp
}

/// Build an ACPI XSDT listing table addresses.
pub fn build_acpi_xsdt(tables: &[u64]) -> Vec<u8> {
    let len = 36 + tables.len() * 8;
    let mut out = vec![0u8; len];
    out[0..4].copy_from_slice(b"XSDT");
    out[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    out[8] = 1;
    out[10..16].copy_from_slice(b"ZUBERO");
    out[16..24].copy_from_slice(b"ZUBEROVM");
    for (i, &addr) in tables.iter().enumerate() {
        let off = 36 + i * 8;
        out[off..off + 8].copy_from_slice(&addr.to_le_bytes());
    }
    out[9] = acpi_checksum(&out);
    out
}

/// Build the ACPI `DSDT` describing a PCI host bridge (`PCI0`) with a static
/// `_PRT` mapping PCI devices 1..14 INTA# to IOAPIC GSIs 10..23, plus the
/// Goldfish Pipe v2 device (`GFSH0003`, `0xD801_0000`, 4 KiB, IRQ 5).
pub fn build_acpi_dsdt() -> Vec<u8> {
    let mut out: Vec<u8> = vec![
        0x44, 0x53, 0x44, 0x54, 0x7a, 0x01, 0x00, 0x00, 0x02, 0x69, 0x5a, 0x55, 0x42, 0x45, 0x52,
        0x4f, 0x5a, 0x55, 0x42, 0x45, 0x52, 0x4f, 0x56, 0x4d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x4e,
        0x54, 0x4c, 0x31, 0x03, 0x23, 0x20, 0x10, 0x45, 0x15, 0x5f, 0x53, 0x42, 0x5f, 0x5b, 0x82,
        0x41, 0x11, 0x50, 0x43, 0x49, 0x30, 0x08, 0x5f, 0x48, 0x49, 0x44, 0x0c, 0x41, 0xd0, 0x0a,
        0x03, 0x08, 0x5f, 0x55, 0x49, 0x44, 0x00, 0x08, 0x5f, 0x50, 0x52, 0x54, 0x12, 0x4b, 0x0a,
        0x0e, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00, 0x0a, 0x0a, 0x12, 0x0b,
        0x04, 0x0c, 0xff, 0xff, 0x02, 0x00, 0x00, 0x00, 0x0a, 0x0b, 0x12, 0x0b, 0x04, 0x0c, 0xff,
        0xff, 0x03, 0x00, 0x00, 0x00, 0x0a, 0x0c, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x04, 0x00,
        0x00, 0x00, 0x0a, 0x0d, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x05, 0x00, 0x00, 0x00, 0x0a,
        0x0e, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x06, 0x00, 0x00, 0x00, 0x0a, 0x0f, 0x12, 0x0b,
        0x04, 0x0c, 0xff, 0xff, 0x07, 0x00, 0x00, 0x00, 0x0a, 0x10, 0x12, 0x0b, 0x04, 0x0c, 0xff,
        0xff, 0x08, 0x00, 0x00, 0x00, 0x0a, 0x11, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x09, 0x00,
        0x00, 0x00, 0x0a, 0x12, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x0a, 0x00, 0x00, 0x00, 0x0a,
        0x13, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x0b, 0x00, 0x00, 0x00, 0x0a, 0x14, 0x12, 0x0b,
        0x04, 0x0c, 0xff, 0xff, 0x0c, 0x00, 0x00, 0x00, 0x0a, 0x15, 0x12, 0x0b, 0x04, 0x0c, 0xff,
        0xff, 0x0d, 0x00, 0x00, 0x00, 0x0a, 0x16, 0x12, 0x0b, 0x04, 0x0c, 0xff, 0xff, 0x0e, 0x00,
        0x00, 0x00, 0x0a, 0x17, 0x14, 0x49, 0x04, 0x5f, 0x43, 0x52, 0x53, 0x08, 0x08, 0x52, 0x42,
        0x55, 0x46, 0x11, 0x37, 0x0a, 0x34, 0x88, 0x0d, 0x00, 0x02, 0x0c, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x01, 0x47, 0x01, 0xf8, 0x0c, 0xf8, 0x0c, 0x01, 0x08,
        0x87, 0x17, 0x00, 0x00, 0x0c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0xff,
        0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x79, 0x00, 0xa4, 0x52,
        0x42, 0x55, 0x46, 0x5b, 0x82, 0x3a, 0x47, 0x46, 0x53, 0x48, 0x08, 0x5f, 0x48, 0x49, 0x44,
        0x0d, 0x47, 0x46, 0x53, 0x48, 0x30, 0x30, 0x30, 0x33, 0x00, 0x08, 0x5f, 0x55, 0x49, 0x44,
        0x00, 0x08, 0x5f, 0x43, 0x52, 0x53, 0x11, 0x1a, 0x0a, 0x17, 0x86, 0x09, 0x00, 0x01, 0x00,
        0x00, 0x01, 0xd8, 0x00, 0x10, 0x00, 0x00, 0x89, 0x06, 0x00, 0x01, 0x01, 0x05, 0x00, 0x00,
        0x00, 0x79, 0x00,
    ];
    let len = out.len() as u32;
    out[4..8].copy_from_slice(&len.to_le_bytes());
    out[9] = 0;
    out[9] = acpi_checksum(&out);
    out
}

/// Build a minimal ACPI 5.0 `FADT` (`FACP`, 268 bytes) referencing `dsdt_addr` and `PM_TMR_BLK`.
pub fn build_acpi_fadt(dsdt_addr: u64) -> Vec<u8> {
    let mut out = vec![0u8; 268];
    out[0..4].copy_from_slice(b"FACP");
    out[4..8].copy_from_slice(&(268u32).to_le_bytes());
    out[8] = 5; // Revision 5
    out[10..16].copy_from_slice(b"ZUBERO");
    out[16..24].copy_from_slice(b"ZUBEROVM");
    // Legacy 32-bit DSDT pointer at offset 40
    out[40..44].copy_from_slice(&(dsdt_addr as u32).to_le_bytes());
    // SCI_INT (IRQ 9) at offset 46
    out[46..48].copy_from_slice(&9u16.to_le_bytes());
    // PM1a_EVT_BLK (0xB000, len 4) & PM1a_CNT_BLK (0xB004, len 2)
    out[56..60].copy_from_slice(&0xB000u32.to_le_bytes());
    out[64..68].copy_from_slice(&0xB004u32.to_le_bytes());
    // PM_TMR_BLK (32-bit I/O port) at offset 76
    out[76..80].copy_from_slice(&(layout::PM_TMR_PORT as u32).to_le_bytes());
    out[88] = 4; // PM1_EVT_LEN
    out[89] = 2; // PM1_CNT_LEN
    out[91] = 4; // PM_TMR_LEN
                 // 64-bit X_DSDT pointer at offset 140
    out[140..148].copy_from_slice(&dsdt_addr.to_le_bytes());
    // X_PM1a_EVT_BLK GAS at offset 148
    out[148] = 1;
    out[149] = 32;
    out[151] = 2;
    out[152..160].copy_from_slice(&0xB000u64.to_le_bytes());
    // X_PM1a_CNT_BLK GAS at offset 172
    out[172] = 1;
    out[173] = 16;
    out[175] = 2;
    out[176..184].copy_from_slice(&0xB004u64.to_le_bytes());
    // X_PM_TMR_BLK Generic Address Structure (GAS) at offset 208 (System I/O, 32-bit width)
    out[208] = 1; // AddressSpaceID = System I/O
    out[209] = 32; // RegisterBitWidth
    out[210] = 0; // RegisterBitOffset
    out[211] = 3; // AccessSize = DWORD
    out[212..220].copy_from_slice(&(layout::PM_TMR_PORT as u64).to_le_bytes());
    out[9] = acpi_checksum(&out);
    out
}

/// Build a minimal ACPI `MADT` (`APIC`) with Local APIC `0xFEE0_0000`, `num_cpus` CPUs, and IOAPIC `0xFEC0_0000`.
pub fn build_acpi_madt(num_cpus: u32) -> Vec<u8> {
    let mut out = vec![0u8; 44];
    out[0..4].copy_from_slice(b"APIC");
    out[8] = 3; // Revision 3
    out[10..16].copy_from_slice(b"ZUBERO");
    out[16..24].copy_from_slice(b"ZUBEROVM");
    // Local Interrupt Controller Address at offset 36
    out[36..40].copy_from_slice(&0xFEE0_0000u32.to_le_bytes());
    // Flags at offset 40: PCAT_COMPAT (1)
    out[40..44].copy_from_slice(&1u32.to_le_bytes());
    // Processor Local APIC entries (type 0, length 8)
    for cpu in 0..num_cpus.max(1) {
        out.extend_from_slice(&[
            0,         // Type: Processor Local APIC
            8,         // Length
            cpu as u8, // ACPI Processor UID
            cpu as u8, // APIC ID
            1, 0, 0, 0, // Flags: Enabled
        ]);
    }
    // I/O APIC entry (type 1, length 12) at 0xFEC0_0000, GSI base 0
    let mut ioapic = [0u8; 12];
    ioapic[0] = 1;
    ioapic[1] = 12;
    ioapic[4..8].copy_from_slice(&0xFEC0_0000u32.to_le_bytes());
    out.extend_from_slice(&ioapic);

    // Interrupt Source Override: legacy IRQ0 -> GSI2 (PIT timer).
    let mut iso0 = [0u8; 10];
    iso0[0] = 2;
    iso0[1] = 10;
    iso0[2] = 0; // ISA bus
    iso0[3] = 0; // source IRQ 0
    iso0[4..8].copy_from_slice(&2u32.to_le_bytes());
    iso0[8..10].copy_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&iso0);

    // Interrupt Source Override: legacy IRQ9 -> GSI9, active-low level (SCI).
    let mut iso9 = [0u8; 10];
    iso9[0] = 2;
    iso9[1] = 10;
    iso9[2] = 0;
    iso9[3] = 9;
    iso9[4..8].copy_from_slice(&9u32.to_le_bytes());
    iso9[8..10].copy_from_slice(&0x000Fu16.to_le_bytes());
    out.extend_from_slice(&iso9);

    let len = out.len() as u32;
    out[4..8].copy_from_slice(&len.to_le_bytes());
    out[9] = acpi_checksum(&out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e820_splits_above_pci_hole() {
        let map = build_e820_map(4 * 1024 * 1024 * 1024); // 4 GiB
        assert_eq!(map.len(), 4);
        assert_eq!(map[0].kind, E820_RAM);
        assert_eq!(map[1].kind, E820_RESERVED);
        assert_eq!(map[2].addr, 0x0010_0000);
        assert_eq!(map[3].addr, layout::HIGH_RAM_START);
        assert_eq!(map[3].size, 1024 * 1024 * 1024);
    }

    #[test]
    fn boot_params_encodes_header_and_e820() {
        let map = build_e820_map(512 * 1024 * 1024);
        let bp = build_boot_params(layout::CMDLINE_ADDR, 32, 0x100_0000, 4096, &map);
        assert_eq!(bp[0x1E8] as usize, map.len());
        assert_eq!(
            u32::from_le_bytes(bp[0x202..0x206].try_into().unwrap()),
            LINUX_HEADER_MAGIC
        );
        assert_eq!(
            u32::from_le_bytes(bp[0x228..0x22C].try_into().unwrap()),
            layout::CMDLINE_ADDR as u32
        );
    }

    #[test]
    fn acpi_checksums_validate() {
        let rsdp = build_acpi_rsdp(layout::ACPI_XSDT_ADDR);
        assert_eq!(acpi_checksum(&rsdp[0..20]), 0);
        assert_eq!(acpi_checksum(&rsdp[0..36]), 0);

        let xsdt = build_acpi_xsdt(&[layout::ACPI_FADT_ADDR, layout::ACPI_MADT_ADDR]);
        assert_eq!(acpi_checksum(&xsdt), 0);
        assert_eq!(&xsdt[0..4], b"XSDT");

        let dsdt = build_acpi_dsdt();
        assert_eq!(acpi_checksum(&dsdt), 0);
        assert_eq!(&dsdt[0..4], b"DSDT");

        let fadt = build_acpi_fadt(layout::ACPI_DSDT_ADDR);
        assert_eq!(acpi_checksum(&fadt), 0);
        assert_eq!(
            u32::from_le_bytes(fadt[40..44].try_into().unwrap()),
            layout::ACPI_DSDT_ADDR as u32
        );
        assert_eq!(
            u64::from_le_bytes(fadt[140..148].try_into().unwrap()),
            layout::ACPI_DSDT_ADDR
        );

        let madt = build_acpi_madt(2);
        assert_eq!(acpi_checksum(&madt), 0);
        assert_eq!(&madt[0..4], b"APIC");
    }

    #[test]
    fn long_mode_gdt_and_page_tables_valid() {
        let gdt = build_long_mode_gdt();
        assert_eq!(gdt[0], 0);
        assert_ne!(gdt[1] & (1 << 53), 0); // L-bit set for 64-bit code
        let (pml4, pdpt, pd) = build_identity_page_tables(layout::PDPT_ADDR, layout::PD_ADDR);
        assert_eq!(pml4[0], layout::PDPT_ADDR | 0x03);
        assert_eq!(pdpt[0], layout::PD_ADDR | 0x03);
        assert_eq!(pd[0], 0x83);
        assert_eq!(pd[1], 0x0020_0083);
    }
}
