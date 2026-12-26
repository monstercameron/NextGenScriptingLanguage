#!/bin/bash
echo "Restart NetworkManager and reload sshd"
sudo systemctl restart NetworkManager.service
sudo systemctl reload sshd.service
