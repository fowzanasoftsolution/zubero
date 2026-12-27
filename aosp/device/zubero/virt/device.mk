# Zubero VirtIO device packages
PRODUCT_NAME := zubero_virt_x86_64
PRODUCT_DEVICE := virt
PRODUCT_BRAND := Zubero
PRODUCT_MODEL := Zubero Virtual Device

PRODUCT_PACKAGES += \
    zubero-guestd \
    hwcomposer.drm_minigbm \
    vulkan.virtio

PRODUCT_COPY_FILES += \
    device/zubero/virt/init.zubero.rc:$(TARGET_COPY_OUT_VENDOR)/etc/init/init.zubero.rc
