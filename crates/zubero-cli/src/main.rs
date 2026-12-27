use std::env;
use std::fs;
use std::net::TcpStream;
use zubero_android::{BootImageHeader, VendorBootHeader};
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
            let written = zubero_android::unsparse_to_file(
                std::path::Path::new(input),
                std::path::Path::new(output),
            )
            .unwrap_or_else(|e| {
                eprintln!("failed to unsparse {input}: {e}");
                std::process::exit(1);
            });
            println!("wrote {written} bytes to {output}");
        }
        "boot" => {
            let mut cfg = VmConfig::default();
            let mut kernel_path: Option<String> = None;
            let mut initrd_path: Option<String> = None;
            let mut disk_paths: Vec<String> = Vec::new();
            let mut use_bootconfig = false;
            let mut run_whpx = false;
            let mut run_seconds: u64 = 120;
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
                    "--disk" => {
                        if let Some(d) = args.get(i + 1) {
                            disk_paths.push(d.clone());
                            i += 1;
                        }
                    }
                    "--bootconfig" => use_bootconfig = true,
                    "--run-seconds" => {
                        if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                            run_seconds = v;
                            i += 1;
                        }
                    }
                    "--dry-run" => {}
                    "--run-whpx" => run_whpx = true,
                    _ => {}
                }
                i += 1;
            }
            #[cfg(not(target_os = "windows"))]
            let _ = run_seconds;
            let ram_bytes = cfg.memory_mb * 1024 * 1024;
            let mut cmdline = cfg.cmdline.clone();
            let mut vm = VmInstance::new(cfg).unwrap_or_else(|e| {
                eprintln!("boot failed: {e}");
                std::process::exit(1);
            });
            for dp in &disk_paths {
                let dev = zubero_virtio::devices::CowBlockDevice::from_file(dp, false)
                    .unwrap_or_else(|e| {
                        eprintln!("failed to open disk {dp}: {e}");
                        std::process::exit(1);
                    });
                let sectors = dev.num_sectors();
                let (base, irq, arg) = vm.attach_block_device(dev);
                cmdline.push(' ');
                cmdline.push_str(&arg);
                println!("disk attached: {dp} ({sectors} sectors, mmio={base:#x}, irq={irq})");
            }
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
                let bc = use_bootconfig.then(|| {
                    zubero_android::build_bootconfig(&[
                        ("androidboot.hardware", "ranchu"),
                        ("androidboot.console", "ttyS0"),
                    ])
                });
                let loaded = zubero_vmm::loader::load_x86_64_kernel_with_bootconfig(
                    &mut vm.mem,
                    ram_bytes,
                    &kbytes,
                    rd.as_deref(),
                    &cmdline,
                    bc.as_deref(),
                )
                .unwrap_or_else(|e| {
                    eprintln!("kernel load failed: {e}");
                    std::process::exit(1);
                });
                println!(
                    "kernel loaded: format={} addr={:#x} size={} initrd_size={}",
                    loaded.format, loaded.kernel_addr, loaded.kernel_size, loaded.initrd_size
                );
                if run_whpx {
                    #[cfg(target_os = "windows")]
                    {
                        println!(
                            "starting kernel at {:#x} on WHPX...",
                            loaded.kernel_addr + 0x200
                        );
                        match zubero_vmm::whpx_runner::boot_loaded_kernel(
                            &mut vm,
                            loaded.kernel_addr,
                            ram_bytes as usize,
                            200_000_000,
                            run_seconds,
                        ) {
                            Ok((exits, _)) => {
                                println!("\n[WHPX stopped cleanly after {exits} exits]")
                            }
                            Err(e) => eprintln!("\n[WHPX exited: {e}]"),
                        }
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        eprintln!("--run-whpx is only supported on Windows");
                    }
                }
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
                let mut vm = VmInstance::new(VmConfig {
                    memory_mb: 4,
                    ..Default::default()
                })
                .unwrap_or_else(|e| {
                    eprintln!("vm init failed: {e}");
                    std::process::exit(1);
                });
                let code: &[u8] = &[
                    0xBA, 0xF8, 0x03, 0x00, 0x00, 0x8B, 0x86, 0x02, 0x02, 0x00, 0x00, 0xEE, 0xC1,
                    0xE8, 0x08, 0xEE, 0xC1, 0xE8, 0x08, 0xEE, 0xC1, 0xE8, 0x08, 0xEE, 0xF4,
                ];
                let out = zubero_vmm::whpx_runner::run_long_mode_payload(
                    &mut vm, 0x2_0000, code, 0x10_0000, 16,
                )
                .unwrap_or_else(|e| {
                    eprintln!("whpx-smoke failed: {e}");
                    std::process::exit(1);
                });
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
