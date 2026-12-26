#!/bin/bash
echo "Regenerate GRUB bootloader configuration"
echo "set timeout=3" | sudo tee /boot/grub/custom.cfg >/dev/null
sudo grub-mkconfig -o /boot/grub/grub.cfg
