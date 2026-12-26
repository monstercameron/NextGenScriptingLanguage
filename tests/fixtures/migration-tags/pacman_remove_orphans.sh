#!/bin/bash
echo "Remove obsolete orphan packages with pacman"
sudo pacman -Rns --noconfirm foo bar
