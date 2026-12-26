#!/bin/bash
echo "Update systemd-boot EFI loader and boot entry"
sudo bootctl update
sudo efibootmgr --bootnext 0001
