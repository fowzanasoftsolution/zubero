# AOSP Device Recipe: `device/zubero/virt`

Open-source AOSP Cuttlefish/VirtIO device configuration for **Zubero**.

## Key Requirements

- VirtIO-native GKI kernel options:
  - `CONFIG_DRM_VIRTIO_GPU=y`
  - `CONFIG_VIRTIO_VSOCKETS=y`
  - `CONFIG_SND_VIRTIO=y`
  - `CONFIG_VIRTIO_BALLOON=y`
  - `CONFIG_VIRTIO_INPUT=y`
  - `CONFIG_VIRTIO_BLK=y`
  - `CONFIG_VIRTIO_NET=y`
- Graphics stack: **Mesa `Venus`** + **`ANGLE`** (for legacy GLES over Vulkan) + **`drm_hwcomposer`** + **`minigbm`**.
- Memory profile: **4 GB+ default RAM** recommended for Android 15–17.
- Binary translation hook (optional, external to Apache-2.0/MIT repo):
  - Upstream AOSP **Berberis** (`frameworks/libs/binary_translation`) ships `riscv64` → `x86_64`.
  - For open-source **ARM64 → x86_64**, attach a community backend such as **Digitalis** or an external module.

## Image Fetch Scripts

- Linux / macOS / Daytona: `./fetch-aosp-image.sh`
- Windows PowerShell: `.\fetch-aosp-image.ps1`
