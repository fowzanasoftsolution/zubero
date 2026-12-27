//! `aarch64` guest layout, Flattened Device Tree (FDT/DTB) builder, GICv3 state machine, and PL011 UART.

/// Standard ARM64 virt machine memory layout constants.
pub mod layout {
    pub const GIC_DIST_ADDR: u64 = 0x0800_0000;
    pub const GIC_DIST_SIZE: u64 = 0x0001_0000;
    pub const GIC_REDIST_ADDR: u64 = 0x080A_0000;
    pub const GIC_REDIST_SIZE: u64 = 0x00F6_0000;
    pub const PL011_UART_ADDR: u64 = 0x0900_0000;
    pub const PL011_UART_SIZE: u64 = 0x0000_1000;
    pub const VIRTIO_MMIO_BASE: u64 = 0x0A00_0000;
    pub const VIRTIO_MMIO_STRIDE: u64 = 0x0000_0200;
    pub const RAM_BASE: u64 = 0x4000_0000;
}

const FDT_MAGIC: u32 = 0xD00D_FEED;
const FDT_VERSION: u32 = 17;
const FDT_LAST_COMP_VERSION: u32 = 16;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

fn align4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

/// Minimal Flattened Device Tree (DTB) encoder for `aarch64` guests.
#[derive(Debug, Default)]
pub struct FdtBuilder {
    structs: Vec<u8>,
    strings: Vec<u8>,
}

impl FdtBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    fn intern_string(&mut self, name: &str) -> u32 {
        let needle = format!("{name}\0");
        let bytes = needle.as_bytes();
        if let Some(pos) = self.strings.windows(bytes.len()).position(|w| w == bytes) {
            return pos as u32;
        }
        let off = self.strings.len() as u32;
        self.strings.extend_from_slice(bytes);
        off
    }

    pub fn begin_node(&mut self, name: &str) {
        self.structs
            .extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        self.structs.extend_from_slice(name.as_bytes());
        self.structs.push(0);
        align4(&mut self.structs);
    }

    pub fn end_node(&mut self) {
        self.structs.extend_from_slice(&FDT_END_NODE.to_be_bytes());
    }

    pub fn prop_bytes(&mut self, name: &str, value: &[u8]) {
        let nameoff = self.intern_string(name);
        self.structs.extend_from_slice(&FDT_PROP.to_be_bytes());
        self.structs
            .extend_from_slice(&(value.len() as u32).to_be_bytes());
        self.structs.extend_from_slice(&nameoff.to_be_bytes());
        self.structs.extend_from_slice(value);
        align4(&mut self.structs);
    }

    pub fn prop_u32(&mut self, name: &str, value: u32) {
        self.prop_bytes(name, &value.to_be_bytes());
    }

    pub fn prop_u64_pair(&mut self, name: &str, a: u64, b: u64) {
        let mut buf = [0u8; 16];
        buf[0..8].copy_from_slice(&a.to_be_bytes());
        buf[8..16].copy_from_slice(&b.to_be_bytes());
        self.prop_bytes(name, &buf);
    }

    pub fn prop_str(&mut self, name: &str, value: &str) {
        let mut buf = value.as_bytes().to_vec();
        buf.push(0);
        self.prop_bytes(name, &buf);
    }

    /// Finalize and emit the big-endian FDT blob.
    pub fn finish(mut self) -> Vec<u8> {
        self.structs.extend_from_slice(&FDT_END.to_be_bytes());
        let header_size: u32 = 40;
        let off_mem_rsvmap: u32 = header_size;
        let mem_rsvmap_size: u32 = 16; // empty terminator entry
        let off_dt_struct: u32 = off_mem_rsvmap + mem_rsvmap_size;
        let size_dt_struct: u32 = self.structs.len() as u32;
        let off_dt_strings: u32 = off_dt_struct + size_dt_struct;
        let size_dt_strings: u32 = self.strings.len() as u32;
        let totalsize: u32 = off_dt_strings + size_dt_strings;

        let mut out = Vec::with_capacity(totalsize as usize);
        for field in [
            FDT_MAGIC,
            totalsize,
            off_dt_struct,
            off_dt_strings,
            off_mem_rsvmap,
            FDT_VERSION,
            FDT_LAST_COMP_VERSION,
            0, // boot_cpuid_phys
            size_dt_strings,
            size_dt_struct,
        ] {
            out.extend_from_slice(&field.to_be_bytes());
        }
        out.extend_from_slice(&[0u8; 16]); // mem_rsvmap terminator
        out.extend_from_slice(&self.structs);
        out.extend_from_slice(&self.strings);
        out
    }
}

/// Build a minimal `aarch64` virt DTB with memory, chosen bootargs, PSCI, GICv3, and PL011 UART.
pub fn build_arm64_dtb(ram_bytes: u64, num_cpus: u32, cmdline: &str) -> Vec<u8> {
    let mut fdt = FdtBuilder::new();
    fdt.begin_node("");
    fdt.prop_str("compatible", "linux,dummy-virt");
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);

    fdt.begin_node("chosen");
    fdt.prop_str("bootargs", cmdline);
    fdt.prop_str("stdout-path", "/pl011@9000000");
    fdt.end_node();

    fdt.begin_node(&format!("memory@{:x}", layout::RAM_BASE));
    fdt.prop_str("device_type", "memory");
    fdt.prop_u64_pair("reg", layout::RAM_BASE, ram_bytes);
    fdt.end_node();

    fdt.begin_node("cpus");
    fdt.prop_u32("#address-cells", 1);
    fdt.prop_u32("#size-cells", 0);
    for cpu in 0..num_cpus.max(1) {
        fdt.begin_node(&format!("cpu@{cpu}"));
        fdt.prop_str("device_type", "cpu");
        fdt.prop_str("compatible", "arm,arm-v8");
        fdt.prop_str("enable-method", "psci");
        fdt.prop_u32("reg", cpu);
        fdt.end_node();
    }
    fdt.end_node();

    fdt.begin_node("psci");
    fdt.prop_str("compatible", "arm,psci-1.0");
    fdt.prop_str("method", "hvc");
    fdt.end_node();

    fdt.begin_node("intc@8000000");
    fdt.prop_str("compatible", "arm,gic-v3");
    fdt.prop_u32("#interrupt-cells", 3);
    fdt.prop_bytes("interrupt-controller", &[]);
    let mut reg = [0u8; 32];
    reg[0..8].copy_from_slice(&layout::GIC_DIST_ADDR.to_be_bytes());
    reg[8..16].copy_from_slice(&layout::GIC_DIST_SIZE.to_be_bytes());
    reg[16..24].copy_from_slice(&layout::GIC_REDIST_ADDR.to_be_bytes());
    reg[24..32].copy_from_slice(&layout::GIC_REDIST_SIZE.to_be_bytes());
    fdt.prop_bytes("reg", &reg);
    fdt.end_node();

    fdt.begin_node("pl011@9000000");
    fdt.prop_str("compatible", "arm,pl011");
    fdt.prop_u64_pair("reg", layout::PL011_UART_ADDR, layout::PL011_UART_SIZE);
    fdt.end_node();

    fdt.end_node();
    fdt.finish()
}

/// Minimal user-space GICv3 interrupt controller state machine (SPIs 32..255).
#[derive(Debug, Clone)]
pub struct Gicv3State {
    pub enabled: bool,
    enabled_mask: [u64; 4],
    pending_mask: [u64; 4],
    active_mask: [u64; 4],
}

impl Default for Gicv3State {
    fn default() -> Self {
        Self::new()
    }
}

impl Gicv3State {
    pub fn new() -> Self {
        Self {
            enabled: false,
            enabled_mask: [0; 4],
            pending_mask: [0; 4],
            active_mask: [0; 4],
        }
    }

    pub fn enable_irq(&mut self, intid: u32) {
        if intid < 256 {
            self.enabled_mask[(intid / 64) as usize] |= 1u64 << (intid % 64);
        }
    }

    pub fn set_pending(&mut self, intid: u32) {
        if intid < 256 {
            self.pending_mask[(intid / 64) as usize] |= 1u64 << (intid % 64);
        }
    }

    /// Acknowledge the lowest-numbered enabled & pending interrupt.
    pub fn acknowledge_irq(&mut self) -> Option<u32> {
        if !self.enabled {
            return None;
        }
        for word in 0..4 {
            let ready = self.enabled_mask[word] & self.pending_mask[word] & !self.active_mask[word];
            if ready != 0 {
                let bit = ready.trailing_zeros();
                let mask = 1u64 << bit;
                self.pending_mask[word] &= !mask;
                self.active_mask[word] |= mask;
                return Some((word as u32) * 64 + bit);
            }
        }
        None
    }

    /// Signal end-of-interrupt for `intid`.
    pub fn eoi(&mut self, intid: u32) {
        if intid < 256 {
            self.active_mask[(intid / 64) as usize] &= !(1u64 << (intid % 64));
        }
    }
}

/// Minimal PL011 UART register state capturing guest TX output.
#[derive(Debug, Default)]
pub struct Pl011Uart {
    pub tx_log: Vec<u8>,
    pub cr: u32,
    pub imsc: u32,
}

impl Pl011Uart {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn write_reg(&mut self, offset: u64, value: u32) {
        match offset {
            0x00 => self.tx_log.push((value & 0xFF) as u8), // DR
            0x30 => self.cr = value,                        // CR
            0x38 => self.imsc = value,                      // IMSC
            _ => {}
        }
    }

    pub fn read_reg(&self, offset: u64) -> u32 {
        match offset {
            0x18 => 0x90, // FR: TXFE | RXFE
            0x30 => self.cr,
            0x38 => self.imsc,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm64_dtb_has_valid_header_and_nodes() {
        let dtb = build_arm64_dtb(4 * 1024 * 1024 * 1024, 4, "console=ttyAMA0");
        assert_eq!(u32::from_be_bytes(dtb[0..4].try_into().unwrap()), FDT_MAGIC);
        let totalsize = u32::from_be_bytes(dtb[4..8].try_into().unwrap()) as usize;
        assert_eq!(totalsize, dtb.len());
        assert!(dtb.windows(b"arm,gic-v3".len()).any(|w| w == b"arm,gic-v3"));
        assert!(dtb
            .windows(b"console=ttyAMA0".len())
            .any(|w| w == b"console=ttyAMA0"));
    }

    #[test]
    fn gicv3_ack_and_eoi_flow() {
        let mut gic = Gicv3State::new();
        gic.enabled = true;
        gic.enable_irq(33);
        gic.set_pending(33);
        assert_eq!(gic.acknowledge_irq(), Some(33));
        assert_eq!(gic.acknowledge_irq(), None);
        gic.eoi(33);
        gic.set_pending(33);
        assert_eq!(gic.acknowledge_irq(), Some(33));
    }

    #[test]
    fn pl011_captures_tx() {
        let mut uart = Pl011Uart::new();
        for &b in b"Zubero" {
            uart.write_reg(0x00, b as u32);
        }
        assert_eq!(uart.tx_log, b"Zubero");
        assert_eq!(uart.read_reg(0x18), 0x90);
    }
}
