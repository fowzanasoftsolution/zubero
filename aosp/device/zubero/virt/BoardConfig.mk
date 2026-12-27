# Zubero VirtIO Board Configuration (AOSP Cuttlefish/VirtIO base)
TARGET_ARCH := x86_64
TARGET_ARCH_VARIANT := x86_64
TARGET_CPU_ABI := x86_64

BOARD_USES_GENERIC_KERNEL_IMAGE := true
BOARD_BOOT_HEADER_VERSION := 4
BOARD_VENDOR_BOOT_HEADER_VERSION := 4

# VirtIO GPU Venus + minigbm + drm_hwcomposer
BOARD_GPU_DRIVERS := virtio_gpu
TARGET_USES_HWC2 := true
BOARD_SEPOLICY_DIRS += device/zubero/virt/sepolicy
