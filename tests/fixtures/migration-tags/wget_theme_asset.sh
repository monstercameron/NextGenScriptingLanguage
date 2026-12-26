#!/bin/bash
echo "Fetch wallpaper asset into user Pictures directory"
wget -qO /tmp/bg.png https://example.invalid/bg.png
mkdir -p "$HOME/Pictures"
cp /tmp/bg.png "$HOME/Pictures/bg.png"
