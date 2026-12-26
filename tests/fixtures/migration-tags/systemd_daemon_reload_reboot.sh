#!/bin/bash
echo "Install omarchy systemd unit and reboot"
sudo tee /etc/systemd/system/omarchy.service >/dev/null <<EOF
[Unit]
Description=Omarchy helper
EOF
sudo systemctl daemon-reload
sudo systemctl reboot
