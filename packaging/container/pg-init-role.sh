#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# The role and the database of Alyvix Server, made once by the official PostgreSQL image when it
# makes a new cluster: it runs the files of /docker-entrypoint-initdb.d as the user postgres, on
# the socket of a server that does not listen on the network yet. The role alyvix logs in with
# the password of the secret file and is no superuser; it owns the database alyvix_server. Then
# the bootstrap superuser postgres loses its password, so it logs in only on the socket inside
# the database container.
#
# The image has read the secret file (POSTGRES_PASSWORD_FILE) into POSTGRES_PASSWORD. psql takes
# the password from the environment (\getenv), so it is on no command line, and the server writes
# no failed statement of this session into its log.
psql --variable ON_ERROR_STOP=1 --no-psqlrc --no-password --username postgres --dbname postgres <<'SQL'
SET log_min_error_statement = panic;
\getenv password POSTGRES_PASSWORD
CREATE ROLE alyvix LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD :'password';
CREATE DATABASE alyvix_server OWNER alyvix;
ALTER ROLE postgres PASSWORD NULL;
SQL
