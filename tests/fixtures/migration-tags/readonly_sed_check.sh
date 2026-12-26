#!/bin/bash
echo "Inspect fstab and stage a copy of hosts in /tmp"
sed 's/a/b/' /etc/fstab >/dev/null
cp /etc/hosts /tmp/hosts
