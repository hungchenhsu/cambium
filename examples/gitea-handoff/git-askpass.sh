#!/bin/sh
# Stock Git requests each Basic authentication field through a private pipe.
case "$1" in
    Username*) printf '%s\n' "$HANDOFF_USERNAME" ;;
    Password*) printf '%s\n' "$HANDOFF_TOKEN" ;;
    *) exit 1 ;;
esac
