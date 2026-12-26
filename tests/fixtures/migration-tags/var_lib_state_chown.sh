#!/bin/bash
echo "Initialize /var/lib/omarchy state and reset migration log"
sudo mkdir -p /var/lib/omarchy
sudo chown root:root /var/lib/omarchy
sudo truncate -s 0 /var/log/omarchy-migrate.log
