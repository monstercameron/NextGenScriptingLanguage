#!/bin/bash
echo "Apply sysctl performance defaults"
sudo tee /etc/sysctl.d/99-omarchy.conf >/dev/null <<EOF
vm.swappiness=10
EOF
