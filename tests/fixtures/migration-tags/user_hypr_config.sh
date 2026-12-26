#!/bin/bash
echo "Ensure Hyprland local configuration file exists"
mkdir -p "${HOME}/.config/hypr"
touch "${HOME}/.config/hypr/local.conf"
