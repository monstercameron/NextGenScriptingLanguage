#!/bin/bash
echo "Promote staged omarchy-tool release in /opt"
sudo mkdir -p /opt/omarchy-tool
sudo mv staging /opt/omarchy-tool/current
sudo rm -rf /opt/omarchy-tool/old
