#!/bin/sh
# ssh asks this for the seedbox password, so it's never on a command line.
printf '%s\n' "$LAB_ASKPASS"
