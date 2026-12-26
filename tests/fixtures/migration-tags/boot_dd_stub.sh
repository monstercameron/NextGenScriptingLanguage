#!/bin/bash
echo "Write fallback EFI stub onto the boot partition"
sudo dd if=/usr/lib/stub of=/boot/efi/EFI/BOOT/BOOTX64.EFI
