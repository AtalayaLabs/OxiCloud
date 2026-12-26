#!/bin/bash

NOW="$(date '+%Y-%m-%d %H:%M:%S')"

# In the environment: the arguments of a process are visible to every user.
export PGPASSWORD="${PGPASSWORD:-postgres}"

pg_dump postgres://postgres@localhost:5432/oxicloud  -F c --disable-triggers > "backup.${NOW}.dump"
