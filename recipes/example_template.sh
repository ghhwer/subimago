#!/bin/sh
# Reads the filled-in config. A real program would use the key; this one only shows that it is there.
get() { sed -n "s/^$1=//p" /root/.hello.conf; }
key=$(get api_key)
echo "Hello $(get name), your key has ${#key} characters."
