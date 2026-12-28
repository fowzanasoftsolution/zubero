# Zubero

**An efficiency-first, multi-process Android Virtual Machine Monitor (VMM) written in Rust.**

[![License: Apache-2.0 OR MIT](https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg)](Cargo.toml)
[![Rust: 2021 Edition](https://img.shields.io/badge/rust-2021%20edition-orange.svg)](Cargo.toml)
[![CI](https://img.shields.io/badge/CI-ubuntu--latest%20%7C%20windows--latest-brightgreen.svg)](.github/workflows/ci.yml)

Zubero splits VM execution, GPU/compositor rendering, guest lifecycle coordination, and desktop UI into isolated processes connected by a versioned binary IPC protocol (`ZUBR`). Its core workspace builds with zero external crate dependencies on Linux, Windows, and macOS.

For full design rationale and long-term goals, see [project-zubero-blueprint-v2.md](project-zubero-blueprint-v2.md).

---

## Current Status

| Milestone | Status | Notes |
| :--- | :--- | :--- |
| 11-crate Rust workspace & CI | Done | `fmt`, `clippy -D warnings`, tests, and release builds pass on Windows & Linux |
| Windows WHPX live execution | Done | Real 64-bit long-mode payload execution, zero-copy `GuestRegion` GPA mapping, xAPIC, IOAPIC (GSI 0–23), i8254 PIT, ACPI PM timer |
| Android 15 boot on WHPX | Done | Boots `Linux 6.6.50-android15` (`kernel-ranchu`) + ramdisk through Ring 3 `/init` to `sys.boot_completed=1`; stable `surfaceflinger`, `zygote64`, and `system_server`; `adb shell` over `virtio-vsock` (host loopback bridge on `127.0.0.1:5555`) |
| VirtIO 1.2 MMIO & PCI devices | Done | `VIRTIO_F_VERSION_1`, persistent multi-queue `SplitVirtqueue`, scatter-gather file-backed `virtio-blk` (with CoW overlay & `RO`), `virtio-console`, `virtio-vsock`, `virtio-input`, `virtio-balloon`; PCI config mechanism #1 + modern `virtio-pci`; host-side legacy LZ4 multi-frame ramdisk expansion |
| Goldfish guest graphics plumbing | Done | Goldfish address-space PCI device + allocator usage patch, Goldfish Pipe v2, ASG transport with host `renderControl` responder, vsock qemud sensors (`QEMUD_SENSORS_MASK=0x00ff`) |
| Multi-process `ZUBR` IPC & snapshots | Done | Continuous `zubero-vmm` + `zubero-gpu-worker` daemons, `zubero-cli control`, dirty-page `ZBSN` snapshot save/restore |
| Desktop window (`zubero-ui`) | Partial | Headless client + optional zero-dep Win32 GDI window (`--features gui` on Windows) pulling live guest frames from `zubero-gpu-worker` (`GetFramebuffer`) with input forwarding |
| Native 3D GPU (`rutabaga_gfx` / `virglrenderer`) | Partial | `zubero-gpu-worker` dynamically loads `rutabaga_gfx_ffi` (`rutabaga_init` + resource 3D/blob/submit API) and selects `venus`/`lavapipe`/`gfxstream` via `--backend`, falling back to `Software2d` when the native library, capset, or Vulkan driver is unavailable; requires a host build of `rutabaga_gfx_ffi` + `virglrenderer` (not vendored) |

---

## Architecture

```mermaid
flowchart LR
    UI["zubero-ui / zubero-cli"] -- "ZUBR IPC (TCP)" --> VMM["zubero-vmm"]
    UI -- "ZUBR IPC (TCP)" --> GPU["zubero-gpu-worker"]
    VMM -- "spawn / ping / shutdown" --> GPU
    VMM -- "WHPX / KVM / HVF" --> Guest["Android Guest VM"]
    VMM -. "VirtIO MMIO (blk, console, input, vsock)" .-> Guest
    Guest --> GuestD["zubero-guestd (vsock:5566)"]
```

- **Minimal dependencies:** Every crate uses only the Rust standard library and workspace siblings (dynamic loading of `WinHvPlatform.dll` on Windows; direct ioctl bindings for `/dev/kvm` on Linux).
- **Fault isolation:** GPU rendering runs in `zubero-gpu-worker` with OS-aware sandbox policy descriptors (`seccomp-bpf`/`landlock`, Windows AppContainer/Job Objects, macOS Seatbelt).
- **Dirty-page snapshots:** `zubero-mem` tracks guest page writes with a lock-free atomic bitmap to export/restore compact `ZBSN` snapshots.

---

## Workspace Layout

| Crate / Path | Responsibility |
| :--- | :--- |
| [`crates/zubero-mem`](crates/zubero-mem) | 4 KiB page-aligned `GuestRegion`, non-overlapping `GuestMemoryMap`, bounds-checked LE access, and atomic `DirtyBitmap` tracking |
| [`crates/zubero-arch`](crates/zubero-arch) | `x86_64` (E820, Linux `boot_params`, GDT/4-level identity page tables, ACPI RSDP/XSDT/DSDT/FADT/MADT) and `aarch64` (FDT/DTB encoder, GICv3, PL011 UART) |
| [`crates/zubero-hv`](crates/zubero-hv) | `X86Vcpu` / `Arm64Vcpu` traits, live Windows WHPX backend (`WinHvPlatform.dll`), Linux `/dev/kvm` ioctl backend, macOS HVF contract, and deterministic `software` backend |
| [`crates/zubero-virtio`](crates/zubero-virtio) | VirtIO 1.2 MMIO transport, `MmioBus`, persistent `SplitVirtqueue`, and devices (`blk` with file/CoW backing & `RO`, `console`, `vsock`, `input`, `balloon`, `net`, `snd`) |
| [`crates/zubero-android`](crates/zubero-android) | `boot.img` (v0–v4) & `vendor_boot.img` (v3–v4) parsers, legacy LZ4 multi-frame `ramdisk.img` decompression/compression/repacking, `bzImage` parser, `bootconfig` builder, streaming `simg` unsparser (`unsparse_to_file`), and 24-byte ADB-over-`vsock` framing |
| [`crates/zubero-gpu-proto`](crates/zubero-gpu-proto) | Versioned `ZUBR` binary framing for `ControlRequest`/`ControlResponse`, `GpuCommand`/`GpuResponse`, and display handle descriptors |
| [`crates/zubero-gpu-worker`](crates/zubero-gpu-worker) | Sandboxed GPU worker TCP server, `Software2d` RGBA8 scanout framebuffer, dynamic `rutabaga_gfx_ffi` FFI runtime (`Venus`, `Lavapipe`, `Gfxstream`) with runtime fallback to `Software2d` |
| [`crates/zubero-guestd`](crates/zubero-guestd) | Minimal guest daemon coordinating display blank, quiesced suspend/resume, and shutdown over `vsock` port `5566` |
| [`crates/zubero-vmm`](crates/zubero-vmm) | Core VMM orchestrator, kernel/`boot.img`/ramdisk loader, WHPX run loop (`COM1`, `i8254 PIT`, `IOAPIC`, ACPI PM timer, watchdog cancel), PCI + modern `virtio-pci`, Goldfish address-space/pipe/ASG host, vsock qemud sensors + ADB bridge, control IPC server, and `ZBSN` snapshots |
| [`crates/zubero-cli`](crates/zubero-cli) | Headless CLI controller (`info`, `version`, `inspect-boot`, `unsparse`, `ramdisk`, `boot`, `whpx-smoke`, `control`) |
| [`crates/zubero-ui`](crates/zubero-ui) | Headless UI state (`FrameStats`, `SensorState`, `KeymapConfig`), `ZUBR` IPC client, and optional Win32 GDI window (`--features gui`) |
| [`aosp/device/zubero/virt`](aosp/device/zubero/virt) | AOSP device tree scaffold (`BoardConfig.mk`, `device.mk`, `init.zubero.rc`, SELinux policy, image fetch scripts) |

---

## Platform Support

| Host OS | Hypervisor Backend | Display Handle Descriptor | Status |
| :--- | :--- | :--- | :--- |
| **Windows** (`x86_64`) | WHPX (`WinHvPlatform.dll`) | `DxgiShared` | Primary dev host; real 64-bit long-mode & Android 15 kernel boot verified |
| **Linux** (`x86_64`) | KVM (`/dev/kvm`, API v12) | `DmaBuf` | Builds & passes all unit tests; hardware execution requires `/dev/kvm` |
| **macOS** | HVF (trait/probe contract) | Metal / MoltenVK | Contract scaffolded; not yet executed on hardware |
| **Any (CI / headless)** | `software` fallback | `Software2d` | Deterministic fallback when no hypervisor device is present |

---

## Getting Started

### Prerequisites

- **Rust** stable toolchain (with `rustfmt` and `clippy`)
- **Windows only (for `--run-whpx` / `whpx-smoke`):** Windows Hypervisor Platform enabled in Windows Features
- **Linux only (for hardware acceleration):** `/dev/kvm` read/write access

### Build & Test

```bash
cargo test --workspace
cargo build --workspace --release --bins
```

### Inspect Host Capabilities

```bash
cargo run --release -p zubero-cli -- info
cargo run --release -p zubero-cli -- version
```

### Run the WHPX 64-Bit Long-Mode Smoke Test (Windows)

```bash
cargo run --release -p zubero-cli -- whpx-smoke
# Expected: whpx-smoke (64-bit long mode): serial="HdrS"
```

### Inspect & Prepare Android Images

```bash
# Inspect boot.img or vendor_boot.img headers
cargo run --release -p zubero-cli -- inspect-boot path/to/boot.img

# Stream-convert a sparse Android image (.simg) to a raw disk image
cargo run --release -p zubero-cli -- unsparse system.img system.raw

# Decompress, compress, or normalize a legacy-LZ4 ramdisk image
cargo run --release -p zubero-cli -- ramdisk decompress ramdisk.img ramdisk.cpio
cargo run --release -p zubero-cli -- ramdisk compress ramdisk.cpio ramdisk.img
cargo run --release -p zubero-cli -- ramdisk repack ramdisk.img ramdisk.repacked.img

# Normalize a stock Android 15 ramdisk.img for direct `--initrd` boot
cargo run --release -p zubero-cli -- ramdisk prepare ramdisk.img ramdisk.prepared.img
```

`ramdisk prepare` normalizes the stock multi-archive cpio payload (adds
`/init.ranchu.rc`, points `fstab.ranchu` at `/dev/block/vdd` without AVB
metadata verification, and reorders `modules.load` for the built-in ranchu
drivers) and recompresses it as legacy LZ4. The resulting image boots the
stock Android 15 `google_apis` system/vendor images to `sys.boot_completed=1`.

### Boot an Android Kernel (Dry-Run or Live WHPX)

```bash
# Validate memory layout, disk attachment, and kernel loading on any OS
cargo run --release -p zubero-cli -- boot \
  --arch x86_64 \
  --memory-mb 512 \
  --vcpus 1 \
  --dry-run

# Boot an x86_64 kernel + ramdisk + read-only block devices on Windows WHPX
cargo run --release -p zubero-cli -- boot \
  --arch x86_64 \
  --memory-mb 512 \
  --kernel path/to/kernel-ranchu \
  --initrd path/to/ramdisk.img \
  --disk path/to/system.raw \
  --disk path/to/vendor.raw \
  --bootconfig \
  --cmdline "console=ttyS0 earlycon=uart,io,0x3f8,115200 clocksource=acpi_pm androidboot.hardware=ranchu" \
  --run-whpx \
  --run-seconds 15

# Boot and stream guest-rendered frames to a managed GPU worker
cargo run --release -p zubero-cli -- boot \
  --arch x86_64 \
  --memory-mb 2048 \
  --vcpus 1 \
  --kernel path/to/kernel-ranchu \
  --initrd path/to/ramdisk.prepared.img \
  --disk path/to/system.raw \
  --disk path/to/vendor.raw \
  --run-whpx \
  --run-seconds 180 \
  --spawn-gpu-worker ./target/release/zubero-gpu-worker
```

> **Note:** On Windows WHPX, Android 15 (`kernel-ranchu`) boots to `sys.boot_completed=1` using the `asg` graphics transport, multi-queue `virtio-pci` devices, writable CoW disk attachments, and a prepared legacy-LZ4 `ramdisk.img` (`zubero-cli ramdisk prepare`). `adb shell` is exposed through the host vsock-to-TCP bridge (`adb connect 127.0.0.1:5555`); override the bridge port with `ZUBERO_VSOCK_HOST_PORT`.

The ASG host tracks guest-created DMA color buffers through Goldfish BAR1
address-space allocations and reads the posted pixels directly from guest
memory on `rcFBPost`, so the in-guest Android RenderEngine output (ANGLE on
SwiftShader in stock `google_apis` images) is captured as RGBA8 frames without
host GL. `zubero-cli boot --gpu host:port` or `--spawn-gpu-worker path`
forwards each posted frame to `zubero-gpu-worker` as a `PresentFrame` command;
`zubero-ui --features gui --window --gpu host:port` then pulls the latest
scanout with `GetFramebuffer` and draws it in the native Win32 window. When
using `--spawn-gpu-worker`, the CLI prints the ephemeral worker address to
attach the UI window.

To avoid Bluetooth HAL churn under the emulated transport (the stock
`google_apis` vendor image aborts `com.google.android.bluetooth` at
`stack_manager.cc:57` when no host Bluetooth backend is present), the test
vendor image can be patched to remove the Bluetooth feature/HAL declarations
and `bt_vhci_forwarder` init service from `/vendor/etc/permissions/android.hardware.bluetooth.xml`,
`/vendor/etc/permissions/handheld_core_hardware.xml`,
`/vendor/etc/vintf/manifest/bluetooth-service-default.xml`,
`/vendor/etc/init/bluetooth-service-default.rc`, and
`/vendor/etc/init/hw/init.ranchu.rc`.

---

## Multi-Process Mode & IPC Control

Start `zubero-vmm` together with a managed `zubero-gpu-worker` subprocess:

```bash
# Terminal 1: Start VMM control server and spawn GPU worker
cargo run --release -p zubero-vmm -- \
  --control 127.0.0.1:17600 \
  --spawn-gpu-worker ./target/release/zubero-gpu-worker \
  --gpu-listen 127.0.0.1:17700

# Terminal 2: Query status, take/restore a ZBSN snapshot, or stop the VM
cargo run --release -p zubero-cli -- control 127.0.0.1:17600 ping
cargo run --release -p zubero-cli -- control 127.0.0.1:17600 status
cargo run --release -p zubero-cli -- control 127.0.0.1:17600 snapshot vm.zbsn
cargo run --release -p zubero-cli -- control 127.0.0.1:17600 restore vm.zbsn
cargo run --release -p zubero-cli -- control 127.0.0.1:17600 stop
```

Attach the UI shell (or open the native Win32 window on Windows):

```bash
# Headless attachment
cargo run --release -p zubero-ui -- \
  --control 127.0.0.1:17600 \
  --gpu 127.0.0.1:17700

# Windows native GDI window with keyboard & mouse forwarding
cargo run --release -p zubero-ui --features gui -- \
  --control 127.0.0.1:17600 \
  --gpu 127.0.0.1:17700 \
  --window
```

Run the standalone GPU worker or guest daemon:

```bash
# Pure-Rust 2D scanout (default)
cargo run --release -p zubero-gpu-worker -- --listen 127.0.0.1:17700

# Native VirGL/Venus or Lavapipe via dynamic rutabaga_gfx_ffi loading
# (set ZUBERO_RUTABAGA_LIB to the shared library path, or pass --rutabaga-lib)
cargo run --release -p zubero-gpu-worker -- --listen 127.0.0.1:17700 --backend venus
cargo run --release -p zubero-gpu-worker -- --backend lavapipe --rutabaga-lib path/to/rutabaga_gfx_ffi.dll

cargo run --release -p zubero-guestd -- --listen 127.0.0.1:5566
```

`--backend` accepts `software2d`, `venus`, `lavapipe`, or `gfxstream`. Native
backends probe `rutabaga_gfx_ffi` at runtime and report a clear fallback reason
if the shared library, required capset, or Vulkan driver is unavailable; the
worker then serves `Software2d` instead of failing. `--backend lavapipe` honors
`ZUBERO_LAVAPIPE_ICD` for selecting a Lavapipe Vulkan ICD JSON.

---

## Development & CI

Every pull request and push to `main` runs the following checks on both `ubuntu-latest` and `windows-latest` (see [`.github/workflows/ci.yml`](.github/workflows/ci.yml)):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace --release --bins
cargo run --release -p zubero-cli -- info
```

On Windows, also check the optional GUI feature:

```bash
cargo clippy -p zubero-ui --features gui --all-targets -- -D warnings
```

---

## Roadmap

- Ship or document reproducible host builds of `rutabaga_gfx_ffi` + `virglrenderer` (with Venus/Lavapipe Vulkan drivers) on Windows and Linux for native 3D acceleration in `zubero-gpu-worker`.
- Expand `zubero-ui` with cross-platform GPU-accelerated presentation and interactive HUD controls.
- Exercise the `/dev/kvm` execution loop end-to-end on bare-metal or nested-virtualization Linux hardware.

---

## License

Dual-licensed under either of:

- **Apache License, Version 2.0**
- **MIT License**

at your option.
