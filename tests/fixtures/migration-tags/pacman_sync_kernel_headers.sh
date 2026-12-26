#!/bin/bash
echo "Install linux-headers and dkms via pacman"
sudo pacman -S --noconfirm --needed linux-headers dkms
