#!/usr/bin/env bash
set -euo pipefail
echo "Zubero AOSP Cuttlefish/VirtIO image fetcher"
echo "Configure AOSP_IMAGE_URL to download your GKI boot.img, vendor_boot.img, init_boot.img, and super.img."
echo "Unsparse super.img for mmap sharing with:"
echo "  zubero-cli unsparse super.simg super.raw"
