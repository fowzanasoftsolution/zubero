use std::env;
use std::fs;
use std::net::TcpStream;
use zubero_android::{unsparse_image, BootImageHeader, VendorBootHeader};
use zubero_arch::GuestArch;
use zubero_gpu_proto::{read_frame, write_frame, ControlRequest, ControlResponse};
use zubero_hv::probe_host;
use zubero_vmm::{VmConfig, VmInstance};

fn print_usage() {
    println!(
        "zubero-cli {} — Headless controller for Zubero Android VMM\n\
         \n\
         USAGE:\n\
           zubero-cli info\n\
           zubero-cli version\n\
           zubero-cli inspect-boot <path>\n\
           zubero-cli unsparse <input.simg> <output.raw>\n\
           zubero-cli boot [--arch x86_64|aarch64] [--memory-mb N] [--vcpus N] [--dry-run]\n\
           zubero-cli control <host:port> <ping|status|pause|resume|stop>",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("help");

    match cmd {
        "version" => {
            println!("zubero-cli {}", env!("CARGO_PKG_VERSION"));
        }
        "info" => {
            let probe = probe_host();
            println!("os: {}", probe.os);
            println!("arch: {}", probe.arch);
            println!("preferred_backend: {}", probe.preferred_backend);
            println!(
                "hardware_accel_available: {}",
                probe.hardware_accel_available
            );
            println!("detail: {}", probe.detail);
        }
        "inspect-boot" => {
            let Some(path) = args.get(1) else {
                eprintln!("usage: zubero-cli inspect-boot <path>");
                std::process::exit(2);
            };
            let data = fs::read(path).unwrap_or_else(|e| {
                eprintln!("failed to read {path}: {e}");
                std::process::exit(1);
            });
            if let Ok(hdr) = BootImageHeader::parse(&data) {
                let (maj, min, pat) = hdr.android_release();
                println!("type: boot.img");
                println!("header_version: {}", hdr.header_version);
                println!("kernel_size: {}", hdr.kernel_size);
                println!("ramdisk_size: {}", hdr.ramdisk_size);
                println!("page_size: {}", hdr.page_size);
                println!("android_release: {maj}.{min}.{pat}");
            } else if let Ok(hdr) = VendorBootHeader::parse(&data) {
                println!("type: vendor_boot.img");
                println!("header_version: {}", hdr.header_version);
                println!("page_size: {}", hdr.page_size);
                println!("vendor_ramdisk_size: {}", hdr.vendor_ramdisk_size);
                println!("dtb_size: {}", hdr.dtb_size);
                println!("cmdline: {}", hdr.cmdline);
            } else {
                eprintln!("unrecognized or invalid Android boot/vendor_boot image: {path}");
                std::process::exit(1);
            }
        }
        "unsparse" => {
            let (Some(input), Some(output)) = (args.get(1), args.get(2)) else {
                eprintln!("usage: zubero-cli unsparse <input.simg> <output.raw>");
                std::process::exit(2);
            };
            let sparse = fs::read(input).unwrap_or_else(|e| {
                eprintln!("failed to read {input}: {e}");
                std::process::exit(1);
            });
            let raw = unsparse_image(&sparse).unwrap_or_else(|e| {
                eprintln!("failed to unsparse {input}: {e}");
                std::process::exit(1);
            });
            fs::write(output, &raw).unwrap_or_else(|e| {
                eprintln!("failed to write {output}: {e}");
                std::process::exit(1);
            });
            println!("wrote {} bytes to {output}", raw.len());
        }
        "boot" => {
            let mut cfg = VmConfig::default();
            let mut kernel_path: Option<String> = None;
            let mut initrd_path: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--arch" => {
                        if let Some(a) = args.get(i + 1) {
                            cfg.arch = match a.as_str() {
                                "x86_64" => GuestArch::X86_64,
                                "aarch64" | "arm64" => GuestArch::Aarch64,
                                other => {
                                    eprintln!("unsupported arch: {other}");
                                    std::process::exit(2);
                                }
                            };
                            i += 1;
                        }
                    }
                    "--memory-mb" => {
                        if let Some(m) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                            cfg.memory_mb = m;
                            i += 1;
                        }
                    }
                    "--vcpus" => {
                        if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                            cfg.vcpus = v;
                            i += 1;
                        }
                    }
                    "--kernel" => {
                        if let Some(p) = args.get(i + 1) {
                            kernel_path = Some(p.clone());
                            i += 1;
                        }
                    }
                    "--initrd" => {
                        if let Some(p) = args.get(i + 1) {
                            initrd_path = Some(p.clone());
                            i += 1;
                        }
                    }
                    "--cmdline" => {
                        if let Some(c) = args.get(i + 1) {
                            cfg.cmdline = c.clone();
                            i += 1;
                        }
                    }
                    "--dry-run" => {}
                    _ => {}
                }
                i += 1;
            }
            let ram_bytes = cfg.memory_mb * 1024 * 1024;
            let cmdline = cfg.cmdline.clone();
            let mut vm = VmInstance::new(cfg).unwrap_or_else(|e| {
                eprintln!("boot failed: {e}");
                std::process::exit(1);
            });
            if let Some(kp) = kernel_path {
                let kbytes = fs::read(&kp).unwrap_or_else(|e| {
                    eprintln!("failed to read kernel {kp}: {e}");
                    std::process::exit(1);
                });
                let rd = initrd_path.as_ref().map(|p| {
                    fs::read(p).unwrap_or_else(|e| {
                        eprintln!("failed to read initrd {p}: {e}");
                        std::process::exit(1);
                    })
                });
                let loaded = zubero_vmm::loader::load_x86_64_kernel(
                    &mut vm.mem,
                    ram_bytes,
                    &kbytes,
                    rd.as_deref(),
                    &cmdline,
                )
                .unwrap_or_else(|e| {
                    eprintln!("kernel load failed: {e}");
                    std::process::exit(1);
                });
                println!(
                    "kernel loaded: format={} addr={:#x} size={} initrd_size={}",
                    loaded.format, loaded.kernel_addr, loaded.kernel_size, loaded.initrd_size
                );
            }
            println!(
                "vm ready: arch={:?} backend={} memory={} MiB vcpus={} dirty_pages={}",
                vm.config.arch,
                vm.backend,
                vm.config.memory_mb,
                vm.config.vcpus,
                vm.mem.total_dirty_pages()
            );
        }
        "whpx-smoke" => {
            #[cfg(target_os = "windows")]
            {
                use zubero_hv::whpx::{
                    is_hypervisor_present, WhpxPartition, WhvRegisterValue,
                    WHV_RUN_VP_EXIT_REASON_X64_HLT, WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS,
                    WHV_X64_REGISTER_CR0, WHV_X64_REGISTER_CR3, WHV_X64_REGISTER_CR4,
                    WHV_X64_REGISTER_CS, WHV_X64_REGISTER_DS, WHV_X64_REGISTER_EFER,
                    WHV_X64_REGISTER_ES, WHV_X64_REGISTER_GDTR, WHV_X64_REGISTER_RAX,
                    WHV_X64_REGISTER_RFLAGS, WHV_X64_REGISTER_RIP, WHV_X64_REGISTER_RSI,
                    WHV_X64_REGISTER_RSP, WHV_X64_REGISTER_SS,
                };
                if !matches!(is_hypervisor_present(), Ok(true)) {
                    eprintln!("WHPX hypervisor not enabled on host");
                    std::process::exit(1);
                }
                let page_size = 4096usize;
                let guest_len = 0x10_0000usize;
                let mut backing = vec![0u8; guest_len + page_size];
                let start = (page_size - (backing.as_ptr() as usize % page_size)) % page_size;
                let guest = &mut backing[start..start + guest_len];
                let gdt = zubero_arch::x86_64::build_long_mode_gdt();
                for (i, e) in gdt.iter().enumerate() {
                    let off = zubero_arch::x86_64::layout::GDT_ADDR as usize + i * 8;
                    guest[off..off + 8].copy_from_slice(&e.to_le_bytes());
                }
                let (pml4, pdpt, pd) = zubero_arch::x86_64::build_identity_page_tables(
                    zubero_arch::x86_64::layout::PDPT_ADDR,
                    zubero_arch::x86_64::layout::PD_ADDR,
                );
                for (base, tbl) in [
                    (zubero_arch::x86_64::layout::PML4_ADDR as usize, &pml4),
                    (zubero_arch::x86_64::layout::PDPT_ADDR as usize, &pdpt),
                    (zubero_arch::x86_64::layout::PD_ADDR as usize, &pd),
                ] {
                    for (i, e) in tbl.iter().enumerate() {
                        guest[base + i * 8..base + i * 8 + 8].copy_from_slice(&e.to_le_bytes());
                    }
                }
                let moff = zubero_arch::x86_64::layout::ZERO_PAGE_ADDR as usize + 0x202;
                guest[moff..moff + 4]
                    .copy_from_slice(&zubero_arch::x86_64::LINUX_HEADER_MAGIC.to_le_bytes());
                let entry: u64 = 0x2_0000;
                let code: &[u8] = &[
                    0xBA, 0xF8, 0x03, 0x00, 0x00, 0x8B, 0x86, 0x02, 0x02, 0x00, 0x00, 0xEE, 0xC1,
                    0xE8, 0x08, 0xEE, 0xC1, 0xE8, 0x08, 0xEE, 0xC1, 0xE8, 0x08, 0xEE, 0xF4,
                ];
                guest[entry as usize..entry as usize + code.len()].copy_from_slice(code);

                let part = WhpxPartition::with_options(1, false).expect("WHPX init failed");
                part.map_guest_ram(guest.as_ptr(), 0, guest_len as u64)
                    .expect("WHvMapGpaRange failed");
                let cs = WhvRegisterValue::segment(
                    0,
                    0xFFFF_FFFF,
                    zubero_arch::x86_64::regs::KERNEL_CS,
                    0xA09B,
                );
                let ds = WhvRegisterValue::segment(
                    0,
                    0xFFFF_FFFF,
                    zubero_arch::x86_64::regs::KERNEL_DS,
                    0xC093,
                );
                let gdtr = WhvRegisterValue::table(
                    (gdt.len() * 8 - 1) as u16,
                    zubero_arch::x86_64::layout::GDT_ADDR,
                );
                part.set_registers(
                    0,
                    &[
                        WHV_X64_REGISTER_CR0,
                        WHV_X64_REGISTER_CR3,
                        WHV_X64_REGISTER_CR4,
                        WHV_X64_REGISTER_EFER,
                        WHV_X64_REGISTER_GDTR,
                        WHV_X64_REGISTER_CS,
                        WHV_X64_REGISTER_DS,
                        WHV_X64_REGISTER_ES,
                        WHV_X64_REGISTER_SS,
                        WHV_X64_REGISTER_RSP,
                        WHV_X64_REGISTER_RSI,
                        WHV_X64_REGISTER_RIP,
                        WHV_X64_REGISTER_RFLAGS,
                        WHV_X64_REGISTER_RAX,
                    ],
                    &[
                        WhvRegisterValue::u64(zubero_arch::x86_64::regs::CR0_LONG_MODE),
                        WhvRegisterValue::u64(zubero_arch::x86_64::layout::PML4_ADDR),
                        WhvRegisterValue::u64(zubero_arch::x86_64::regs::CR4_PAE),
                        WhvRegisterValue::u64(zubero_arch::x86_64::regs::EFER_LONG_MODE),
                        gdtr,
                        cs,
                        ds,
                        ds,
                        ds,
                        WhvRegisterValue::u64(zubero_arch::x86_64::layout::BOOT_STACK_TOP),
                        WhvRegisterValue::u64(zubero_arch::x86_64::layout::ZERO_PAGE_ADDR),
                        WhvRegisterValue::u64(entry),
                        WhvRegisterValue::u64(0x2),
                        WhvRegisterValue::u64(0),
                    ],
                )
                .unwrap();
                let mut out = String::new();
                for _ in 0..16 {
                    let exit = part.run_vp(0).unwrap();
                    match exit.exit_reason {
                        WHV_RUN_VP_EXIT_REASON_X64_IO_PORT_ACCESS => {
                            let (is_write, _, port, rax) = exit.io_port_access();
                            if is_write && (0x3F8..=0x3FF).contains(&port) {
                                out.push((rax & 0xFF) as u8 as char);
                            }
                            let next = exit.rip() + exit.instruction_length();
                            part.set_registers(
                                0,
                                &[WHV_X64_REGISTER_RIP],
                                &[WhvRegisterValue::u64(next)],
                            )
                            .unwrap();
                        }
                        WHV_RUN_VP_EXIT_REASON_X64_HLT => break,
                        other => panic!("unexpected WHPX exit: {other:#x}"),
                    }
                }
                println!("whpx-smoke (64-bit long mode): serial={out:?}");
            }
            #[cfg(not(target_os = "windows"))]
            {
                println!("whpx-smoke is only available on Windows hosts");
            }
        }
        "control" => {
            let (Some(addr), Some(action)) = (args.get(1), args.get(2)) else {
                eprintln!("usage: zubero-cli control <host:port> <ping|status|pause|resume|stop|snapshot <path>|restore <path>>");
                std::process::exit(2);
            };
            let req = match action.as_str() {
                "ping" => ControlRequest::Ping,
                "status" => ControlRequest::GetStatus,
                "pause" => ControlRequest::Pause,
                "resume" => ControlRequest::Resume,
                "stop" => ControlRequest::Stop,
                "snapshot" => {
                    let Some(path) = args.get(3) else {
                        eprintln!("usage: zubero-cli control <host:port> snapshot <path>");
                        std::process::exit(2);
                    };
                    ControlRequest::RequestSnapshot { path: path.clone() }
                }
                "restore" => {
                    let Some(path) = args.get(3) else {
                        eprintln!("usage: zubero-cli control <host:port> restore <path>");
                        std::process::exit(2);
                    };
                    ControlRequest::RestoreSnapshot { path: path.clone() }
                }
                other => {
                    eprintln!("unknown control action: {other}");
                    std::process::exit(2);
                }
            };
            let mut stream = TcpStream::connect(addr).unwrap_or_else(|e| {
                eprintln!("connect {addr} failed: {e}");
                std::process::exit(1);
            });
            write_frame(&mut stream, &req.encode()).unwrap();
            let raw = read_frame(&mut stream).unwrap();
            let resp = ControlResponse::decode(&raw).unwrap();
            println!("{resp:?}");
        }
        "help" | "-h" | "--help" => print_usage(),
        other => {
            eprintln!("unknown command: {other}");
            print_usage();
            std::process::exit(2);
        }
    }
}
