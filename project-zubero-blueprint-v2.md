# Project Zubero: Revised Architecture Blueprint (v2)

**Zubero** is an open-source, efficiency-first, multi-process Android Virtual Machine Monitor (VMM) written in Rust. It replaces legacy QEMU/Goldfish hardware emulation with hardware virtualization, VirtIO 1.2+ paravirtualized devices, a sandboxed Vulkan (`Venus`) graphics worker, and a zero-copy desktop frontend.

---

## 1. Architectural Evolution (v1 → v2 Audit Summary)

This revised blueprint addresses seven critical systems-engineering risks identified during adversarial architectural review:

| Area | Draft v1 Flaw | Draft v2 Architectural Fix |
| :--- | :--- | :--- |
| **Graphics & FFI Boundary** | Bundled `gfxstream` inside the core VMM; ignored Mesa 27.0 dropping `gfxstream`. | Establish a **Rust-Core + Sandboxed C-FFI Boundary**; standardize on **Vulkan `Venus` (`virglrenderer`)** + **Lavapipe** fallback, with `gfxstream` strictly as an optional feature plugin. |
| **Guest Image & HALs** | Assumed stock Android Studio AVD images would boot on pure VirtIO. | Target **AOSP Cuttlefish / VirtIO-native GKI images** directly and maintain a lightweight open-source `device/zubero/virt` AOSP build recipe (`Mesa Venus` + `ANGLE`/`Zink` + `drm_hwcomposer`). |
| **ARM64 App Compatibility** | Ignored ARM64 NDK (`.so`) compatibility on x86_64 hosts. | Treat **ARM64-on-ARM64** as a first-class tier (100% native NDK support) and expose a clean, user-pluggable guest binary translation hook on x86_64 (note: upstream AOSP `Berberis` only ships `riscv64` → `x86_64`; ARM64-on-x86_64 uses community backends such as **Digitalis** or external modules). |
| **Hypervisor Abstraction** | Single flat trait hiding KVM, WHPX, and HVF differences. | Decouple `zubero-arch` (`x86_64` vs `aarch64`) from `zubero-hv` (`kvm`, `whpx`, `hvf`), owning platform-native IRQ models (in-kernel KVM IRQChip, Windows WHPX, and Rust user-space GICv3 on Apple Silicon). |
| **GPU Snapshot Safety** | Dumped RAM/disk while host Vulkan driver state remained live. | Implement a **Two-Tier Strategy**: fast cold-boot optimization first, followed by **Quiesced Suspend-to-RAM (S3) / PSCI Snapshots** coordinated with a tiny guest agent over `vsock`. |
| **Process Isolation** | Ran C/C++ 3D graphics translation inside the main VMM process. | Isolate `zubero-gpu-worker` into a **separate sandboxed subprocess** (`vhost-user` / shared-memory ring protocol) using `seccomp-bpf`/`landlock`, AppContainer / Job Objects, or Seatbelt. |
| **Scope Control** | Parallel multi-OS and multi-feature buildout. | Enforce a **4-Milestone Vertical Slice Roadmap**: Linux x86_64 KVM first (remote builds/tests via **Daytona CLI**, `/dev/kvm` runners for boot exit gates) alongside explicit **Windows x86_64 WHPX** host support without flat lowest-common-denominator traits, then macOS Apple Silicon. |

---

## 2. Multi-Process System Topology

To maximize security, stability, and headless CI/CD compatibility, every running **Zubero** instance uses a **three-process architecture**:

```text
┌─────────────────────────────────────────────────────────────────────────┐
│                         zubero-ui / zubero-cli                          │
│   100% Rust | winit + wgpu + egui HUD | Detachable | Multi-Instance     │
└───────────────────▲──────────────────────────────────▲──────────────────┘
                    │ Zero-Copy Display Handles        │ Control IPC
                    │ (dma_buf / IOSurface / DXGI)     │ (UDS / Named Pipe)
┌───────────────────┴──────────────────┐  ┌────────────┴──────────────────┐
│          zubero-gpu-worker           │  │          zubero-vmm           │
│  Sandboxed Subprocess (seccomp/etc.) │  │  100% Pure Rust Core VMM      │
│  • rutabaga_gfx + virglrenderer      │◄─┤  • vCPU loop & IRQ routing    │
│  • Vulkan Venus / Lavapipe fallback  │  │  • Guest RAM (memfd / shm)    │
│  • Strict C/C++ FFI boundary         │  │  • VirtIO (blk, net, vsock,   │
└──────────────────────────────────────┘  │    input, snd, balloon, fs)   │
     vhost-user / Shared-Memory Ring      └───────────────────────────────┘
```

### Process Responsibilities

1. **`zubero-vmm` (100% Pure Rust — Core Hypervisor Process)**
   * Owns vCPU execution loops, guest physical RAM (`memfd` on Linux, anonymous/named shared memory sections on Windows), VirtIO PCI transport, storage, networking, audio, input, and interrupt routing.
   * Contains zero C/C++ graphics driver code and zero GUI dependencies.
2. **`zubero-gpu-worker` (Sandboxed Subprocess — Strict FFI Boundary)**
   * Connects to `zubero-vmm` over a `vhost-user`-style IPC socket (Unix Domain Socket on Linux/macOS, Named Pipe / `AF_UNIX` on Windows) paired with shared guest memory descriptors.
   * Uses a shared-memory ring contract defined upfront in `zubero-gpu-proto` so moving `virtio-gpu` 2D scanout into this worker during Milestone 3 does not require rewriting the display path.
   * Runs `rutabaga_gfx` + `virglrenderer` (`Venus` Vulkan context + DRM native context where supported) or `Lavapipe` software Vulkan for headless CI.
   * Exports rendered Android display buffers via OS-native zero-copy handles (`dma_buf` on Linux, `IOSurface` on macOS, DXGI shared handles via `VK_KHR_external_memory_win32` / NT handles on Windows).
   * Strictly sandboxed (`seccomp-bpf` + `landlock` on Linux, AppContainer / Job Objects on Windows, Seatbelt on macOS) so a buggy guest shader or host driver crash triggers a clean worker restart rather than crashing the VMM or risking a VM escape.
3. **`zubero-ui` / `zubero-cli` (100% Pure Rust — Control & Presentation Process)**
   * Communicates with `zubero-vmm` over lightweight, length-prefixed binary IPC on Unix Domain Sockets (Linux/macOS) or Named Pipes (Windows) rather than pulling in heavy gRPC runtime overhead.
   * Imports zero-copy display textures from `zubero-gpu-worker` into a `wgpu` swapchain (using platform `wgpu` HAL interop where needed) and composites a lightweight `egui` HUD (FPS/frame-time graph, battery/GPS sliders, keymap editor, docked `logcat`).
   * Can detach completely without stopping the VM, enabling zero-UI headless CI/CD farms via `zubero-cli`.

---

## 3. Cargo Workspace & Crate Boundaries

```text
zubero/
├── Cargo.toml
├── crates/
│   ├── zubero-vmm/        # Pure-Rust VMM binary orchestrating vCPUs, RAM, devices & IPC
│   ├── zubero-cli/        # Headless CLI controller for automation, CI/CD & Daytona runs
│   ├── zubero-arch/       # x86_64 (ACPI, E820) & aarch64 (DTB, user-space GICv3, PL011)
│   ├── zubero-hv/         # Platform hypervisor backends: hv-kvm, hv-whpx, hv-hvf
│   ├── zubero-mem/        # Guest physical RAM (vm-memory), dirty-page tracking, shm
│   ├── zubero-virtio/     # Virtqueue engine + blk, net (smoltcp+NAT), vsock, input, snd, balloon, fs
│   ├── zubero-gpu-proto/  # Shared-memory ring & IPC protocol (vmm <-> gpu-worker <-> ui)
│   ├── zubero-gpu-worker/ # Sandboxed rutabaga_gfx + virglrenderer (Venus / Lavapipe)
│   ├── zubero-android/    # boot.img / vendor_boot / init_boot parser, bootconfig, AVB, ADB-vsock
│   ├── zubero-guestd/     # Tiny Rust daemon inside Android for quiesced S3/PSCI snapshots & metrics
│   └── zubero-ui/         # winit + wgpu + egui desktop shell, keymapper, multi-instance manager
└── aosp/
    └── device/zubero/virt/ # Open-source AOSP Cuttlefish/VirtIO build recipe, SELinux/init & image scripts
```

| Crate | Language Purity | Core Responsibility |
| :--- | :--- | :--- |
| **`zubero-vmm`** | 100% Rust | Core hypervisor host binary wiring `zubero-arch`, `zubero-hv`, `zubero-mem`, `zubero-virtio`, and `zubero-android`, exposing control IPC over UDS / Named Pipe. |
| **`zubero-cli`** | 100% Rust | Lightweight headless frontend driving `zubero-vmm` lifecycle, image fetching, snapshot commands, and CI/CD automation without GPU/GUI dependencies. |
| **`zubero-arch`** | 100% Rust | Architecture-specific machine definitions: `x86_64` (ACPI tables including S3, E820 memory map, boot params) and `aarch64` (Flattened Device Tree / DTB generator, PSCI, user-space GICv3 state machine, PL011 UART). |
| **`zubero-hv`** | 100% Rust (OS syscalls) | Backend-specific adapters (`hv-kvm` via `kvm-ioctls`/`kvm-bindings`, `hv-whpx` via `windows-sys`, `hv-hvf`) exposing architecture-aware traits rather than forcing lowest-common-denominator emulation. |
| **`zubero-mem`** | 100% Rust | Shared-memory guest RAM regions (`vm-memory` + `vmm-sys-util`), dirty-page bitmap tracking, and safe volatile slices. |
| **`zubero-virtio`** | 100% Rust | Split/packed virtqueue engine (`virtio-queue` / `vhost` compatible) + pure-Rust devices: `virtio-blk` (async `io_uring`/IOCP + CoW overlay), `virtio-net` (`smoltcp` user-space stack + NAT/DHCP/DNS/ICMP proxy), `virtio-vsock`, `virtio-input`, `virtio-snd` (`cpal`), `virtio-balloon`, `virtio-fs`. |
| **`zubero-gpu-proto`** | 100% Rust | Versioned IPC protocol and shared-memory ring framing between `zubero-vmm`, `zubero-gpu-worker`, and `zubero-ui`. |
| **`zubero-gpu-worker`** | Rust + Isolated FFI | `rutabaga_gfx` dispatcher over `virglrenderer` (Vulkan `Venus` + 2D scanout) and optional feature-flagged `gfxstream` / `Lavapipe` backends. |
| **`zubero-android`** | 100% Rust | Android-specific boot & tooling: `boot.img` / `vendor_boot.img` / `init_boot.img` parser (`linux-loader` compatible), `bootconfig` builder, AVB `vbmeta` support, sparse image (`simg`) reader/unsparser, ADB-over-`vsock` bridge. |
| **`zubero-guestd`** | 100% Rust | Minimal guest-side agent communicating over `virtio-vsock` (packaged with SELinux policy and `init.*.rc` rules in `aosp/device/zubero/virt`) to coordinate clean display blanking and Suspend-to-RAM for snapshots. |
| **`zubero-ui`** | 100% Rust | Native `winit` + `wgpu` + `egui` desktop shell, multi-instance manager, TOML keymapper/macro engine, and sensor simulator. |

---

## 4. Graphics & Android Guest Stack

To remain aligned with upstream Linux/Mesa and avoid maintaining proprietary guest drivers:

* **Vulkan-First Virtualization (`Venus`):** Standardize on **Vulkan `Venus`** (`virtio-gpu` + `virglrenderer` 1.0+ with host blob memory) for 3D acceleration. Because Mesa 27.0 removed `gfxstream` from its main tree (leaving `Venus` as the sole in-tree Vulkan virtualization driver), modern Android (`SkiaVk` for SystemUI/compositing + `ANGLE` to translate legacy OpenGL ES apps onto Vulkan) allows a **single Vulkan virtualization path** to run both modern Vulkan games and legacy GLES apps cleanly.
* **Cross-Platform Graphics Maturity:**
  * **Linux Host:** Production-ready (`Venus` + `virglrenderer` with `dma_buf` zero-copy and `virgl_render_server` isolation).
  * **Windows Host:** Supported / vendor-dependent (relies on host ICD support for `VK_KHR_external_memory_win32` / NT handles exported to DXGI shared handles; `Lavapipe` fallback available when drivers lack required extensions).
  * **macOS Host:** Experimental / constrained (no native Vulkan or `dma_buf`; relies on Metal/`IOSurface`). Milestone 4 must explicitly evaluate **MoltenVK + Zink**, a **`gfxstream` Metal backend**, or a native Metal transport rather than assuming stock `Venus`.
* **Upstream Mesa/AOSP Alignment:** Because `Venus`, `drm_hwcomposer`, and `minigbm` live upstream in Mesa and AOSP, guest image maintenance stays minimal.
* **Headless & Fallback Mode:** Support **Lavapipe** (software Vulkan) inside `zubero-gpu-worker` so CI runners (including Daytona sandboxes without physical GPUs) and hosts with unsupported GPUs can still boot Android reliably.
* **Guest Image Policy:** Maintain an open-source **`aosp/device/zubero/virt`** manifest (based on AOSP Cuttlefish / VirtIO targets) that downloads or builds clean, reproducible GKI images pre-configured with `CONFIG_DRM_VIRTIO_GPU=y`, `CONFIG_VIRTIO_VSOCKETS=y`, `virtio-snd`, `zubero-guestd` (`init.*.rc` + SELinux policy), and a 4 GB+ default RAM profile for Android 15–17 compatibility.

---

## 5. Efficiency & Performance Engineering

1. **Sub-5-Second Cold Boots:**
   * Use asynchronous `io_uring` (Linux) and overlapped I/O / IOCP (Windows) in `virtio-blk` with a read-ahead cache over sparse Copy-on-Write (CoW) disk layers.
   * Unsparse AOSP `super.img` (`simg` → raw) during image setup and keep the raw image read-only and memory-mapped (`mmap`) so multiple emulator instances share the same physical host RAM pages for Android's system partition.
2. **GPU-Safe Quiesced Snapshots (S3 / PSCI Suspend):**
   * On snapshot request, `zubero-vmm` signals `zubero-guestd` over `virtio-vsock` to trigger Android display blanking and `Suspend-to-RAM` (`mem` sleep), cleanly flushing `SurfaceFlinger` and releasing host Vulkan contexts.
   * Platform support requires **ACPI S3** tables/handling on `x86_64` and **PSCI `SYSTEM_SUSPEND`** on `aarch64`, plus full serialization of vCPU registers/MSRs, timers, interrupt controllers (KVM IRQChip / WHPX / GICv3), and VirtIO device states.
   * Once vCPUs park cleanly, `zubero-vmm` writes compressed dirty RAM pages (`zstd`) and forks the CoW disk overlay. On resume, Android wakes from suspend and recreates its swapchain cleanly with zero GPU corruption.
3. **Aggressive Idle Power Management:**
   * Automatically pause non-essential timers and reclaim unused guest page cache via `virtio-balloon` when the UI window is minimized or unfocused.
4. **Dual-Track CPU Architecture Strategy:**
   * **ARM64 Hosts (Apple Silicon, ARM64 Linux, Windows on ARM):** Native ARM64 Android execution—100% compatibility with real-world ARM64 APKs and games at near-metal efficiency.
   * **x86_64 Hosts (Linux KVM, Windows WHPX):** Native x86_64 Android execution for fast developer workflows, with a documented plugin interface inside `aosp/device/zubero/virt` allowing users to attach binary translation layers outside the Apache-2.0/MIT repository.
     * *Clarification on `Berberis`:* Upstream open-source AOSP `Berberis` (`frameworks/libs/binary_translation`) ships only a **`riscv64` → `x86_64`** backend; Google's ARM64 `libndk_translation.so` is proprietary/closed-source. For open-source ARM64-on-x86_64 translation, users can plug in community ARM64 backends (such as **Digitalis**) targeting Berberis or external modules.

---

## 6. Phased 4-Milestone Execution Roadmap

> **Engineering Rule & Developer Workflow:** Keep `zubero-arch` and `zubero-hv` strictly decoupled from day one. Use **Daytona CLI** for remote Linux builds, unit tests, and headless/Lavapipe integration runs (using `/dev/kvm`-enabled runners for hardware KVM boot exit gates), while keeping **Windows (`x86_64` WHPX)** supported as an explicit target host using platform-native backends (`windows-sys`, IOCP, Named Pipes, DXGI shared handles).

### Milestone 1 — Pure-Rust Headless Boot (Target: Linux x86_64 KVM + Windows WHPX bring-up, \~6–10 Weeks)

* **Build:** `zubero-mem`, `zubero-arch` (`x86_64`), `zubero-hv` (`hv-kvm` primary; `hv-whpx` skeleton/trait verification), `zubero-virtio` (`virtio-blk`, `virtio-console`, `virtio-vsock`), `zubero-android` (`boot.img` + `bootconfig` loader + `simg` unsparser), `zubero-vmm`, and `zubero-cli`.
* **Exit Gate:** Boot a stock AOSP Cuttlefish GKI kernel + `userdata.img` to `sys.boot_completed=1` and connect via `adb shell` over `virtio-vsock` (plus passing unit/headless CI checks via Daytona CLI and verifying `cargo check`/`cargo test` on Windows).

### Milestone 2 — 2D Display, Input & Open-Source v0.1 Release (\~6–8 Weeks)

* **Build:** Define `zubero-gpu-proto` upfront, implement `virtio-gpu` 2D scanout, `virtio-input` (mouse-to-touch + keyboard), `virtio-net` (`smoltcp` + NAT/DHCP/DNS proxy), and the minimal `zubero-ui` window (`winit` + `wgpu`).
* **Exit Gate:** Boot visually to the Android launcher, browse the web via rootless networking, install an APK via drag-and-drop, and publish **v0.1** under **Apache-2.0 / MIT** with a one-command script to fetch a test AOSP image.

### Milestone 3 — Sandboxed 3D Vulkan (`Venus`) & Core Polish (\~8–12 Weeks)

* **Build:** Extract `zubero-gpu-worker` into a sandboxed subprocess (`seccomp-bpf` + `landlock` on Linux, AppContainer / Job Objects on Windows) running `rutabaga_gfx` + `virglrenderer` (`Venus` + zero-copy `dma_buf` / DXGI swapchain, `Lavapipe` fallback). Add `virtio-snd` (`cpal`), `virtio-balloon`, and the `egui` performance/sensor HUD.
* **Exit Gate:** Run 60+ FPS Vulkan benchmarks and `SkiaVk` Android SystemUI smoothly with under 150 MB of host VMM+UI overhead (excluding guest RAM).

### Milestone 4 — Full Cross-Platform Parity & Power Features (Community Phase)

* **Windows (`x86_64`) Full Parity:** Complete production-hardened `hv-whpx` execution, overlapped I/O/IOCP `virtio-blk`, Named Pipe IPC, `AppContainer` sandboxing, and `DXGI` shared-texture `wgpu` zero-copy presentation (with driver compatibility matrix for `Venus` vs `Lavapipe`).
* **macOS Apple Silicon (`aarch64`):** Implement `zubero-arch/aarch64` (DTB + PSCI + pure-Rust user-space GICv3), `hv-hvf`, Seatbelt sandboxing, and `IOSurface` scanout — explicitly selecting between MoltenVK + Zink, a `gfxstream` Metal backend, or native Metal transport for 3D acceleration.
* **Advanced Differentiators:** Quiesced S3 / PSCI instant snapshots (`zubero-guestd` + SELinux/`init`), foldable hinge/sensor scripting, TOML gaming keymapper/macros, and shared raw `super.img` multi-instance orchestration.
