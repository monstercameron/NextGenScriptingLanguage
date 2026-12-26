#!/bin/bash
echo "Rebuild UKI image with dracut and ukify"
sudo dracut --force
sudo ukify build
