# Zubero — Multi-Process Android VMM in Rust

**Zubero** is an open-source, efficiency-first, multi-process Android Virtual Machine Monitor (VMM) written in Rust. See [project-zubero-blueprint-v2.md](project-zubero-blueprint-v2.md) for the full architecture blueprint.

## Workspace Layout

- `crates/zubero-mem` — Guest physical memory regions, bounds-checked access, and atomic dirty-page bitmap tracking.
- `crates/zubero-arch` — `x86_64` (E820, Linux `boot_params`, ACPI RSDP/XSDT/FADT/MADT) and `aarch64` (FDT/DTB encoder, GICv3 state machine, PL011 UART).
- `crates/zubero-hv` — Architecture-aware hypervisor traits + `hv-kvm` (Linux probe), `hv-whpx` (Windows `WinHvPlatform.dll` probe), `hv-hvf` (macOS contract), and deterministic `software` backend for CI/tests.
- `crates/zubero-virtio` — Split virtqueue engine, VirtIO MMIO transport, and pure-Rust devices (`blk` with CoW overlay, `console`, `vsock`, `input`, `balloon`, `net`, `snd`).
- `crates/zubero-gpu-proto` — Versioned, length-prefixed binary IPC protocol for `vmm <-> gpu-worker <-> ui/cli` and cross-platform zero-copy display handle descriptors.
- `crates/zubero-gpu-worker` — Sandboxed 2D/3D worker (`seccomp-bpf`/`landlock`, AppContainer/Job Objects, Seatbelt descriptors), software 2D scanout framebuffer, and backend selector (`Venus`, `Lavapipe`, optional `gfxstream`).
- `crates/zubero-android` — `boot.img` (v0–v4) & `vendor_boot.img` (v3–v4) parsers, `bootconfig` builder, sparse image (`simg`) reader/unsparser, and ADB-over-`vsock` framing.
- `crates/zubero-guestd` — Minimal guest-side daemon speaking control/suspend commands over `vsock`.
- `crates/zubero-vmm` — Core VMM orchestrator, VM lifecycle, control IPC server, and snapshot dirty-page format.
- `crates/zubero-cli` — Headless CLI (`info`, `inspect-boot`, `unsparse`, `boot`, `control`, `version`).
- `crates/zubero-ui` — Desktop/HUD shell state (`FrameStats`, `SensorState`, `KeymapConfig`) and IPC client bridge (optional native GUI feature ready for `winit` + `wgpu` + `egui`).
- `aosp/device/zubero/virt` — AOSP Cuttlefish/VirtIO device tree scaffold, `init.zubero.rc`, SELinux policy, and image fetch scripts.

## Quick Start

```bash
cargo test --workspace
cargo run -p zubero-cli -- info
cargo run -p zubero-cli -- boot --memory-mb 512 --dry-run
```
