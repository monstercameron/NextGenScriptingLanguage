#!/bin/bash
echo "Replace oldpkg with newpkg"
sudo pacman -R --noconfirm oldpkg
sudo pacman -S --noconfirm newpkg
