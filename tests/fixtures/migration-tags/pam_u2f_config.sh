#!/bin/bash
echo "Enable U2F authentication in PAM sudo config"
echo "auth sufficient pam_u2f.so" | sudo tee -a /etc/pam.d/sudo >/dev/null
sudo chmod 644 /etc/pam.d/sudo
sudo reboot
