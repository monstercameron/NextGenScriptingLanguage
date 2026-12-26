#!/bin/bash
echo "Enable and start the Bluetooth service"
sudo systemctl enable --now bluetooth.service
