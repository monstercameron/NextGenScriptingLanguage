#!/bin/bash
echo "Drain old snapper snapshots safely"
rm "$TARGET_DIR/old"
cat <<'EOF'
sudo reboot
EOF
