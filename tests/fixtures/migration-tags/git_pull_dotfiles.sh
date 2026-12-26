#!/bin/bash
echo "Update dotfiles repository from origin"
git fetch origin
git pull --ff-only
