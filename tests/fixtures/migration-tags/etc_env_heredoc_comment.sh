#!/bin/bash
echo "Append default editor to /etc/environment"
# Example only: sudo rm -rf /boot
sudo tee -a /etc/environment >/dev/null <<'EOF'
# sudo pacman -Rns linux
EDITOR=nvim
EOF
