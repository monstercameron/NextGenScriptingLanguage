#!/bin/bash
echo "Download and install tool binary into /opt/tool"
curl -fsSL https://example.invalid/tool.tar.gz -o /tmp/tool.tar.gz
sudo install -Dm755 /tmp/tool.tar.gz /opt/tool/bin/tool
