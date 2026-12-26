#!/bin/bash
echo "Update Limine kernel command line parameters"
sudo sed -i 's/quiet/quiet splash/' /etc/default/limine
sudo limine-update
