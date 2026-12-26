#!/bin/bash
echo "Enable PipeWire user audio services"
systemctl --user enable --now pipewire.service pipewire-pulse.service
