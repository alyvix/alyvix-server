// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

pub mod bootstrap;
pub mod legacy;
pub mod performances;
pub mod tls_init;

use std::time::Duration;

use sea_orm::sqlx::ConnectOptions;
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sea_orm::{DatabaseConnection, DbBackend, DbErr, Statement, Value};

use crate::config::DatabaseConfig;
use crate::secrets::SecretString;

/// Quote a PostgreSQL identifier (DDL statements cannot take identifiers as parameters).
pub fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Parameterized PostgreSQL statement.
pub fn statement<I>(sql: impl Into<String>, values: I) -> Statement
where
    I: IntoIterator<Item = Value>,
{
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

/// Where PostgreSQL looks for a name that has no schema. The schema `alpha` of the new test cases
/// is added after the default ones, because the ORM writes the name of an enum type alone when it
/// casts a value to it. It is the last one, so no name of the public schema changes its meaning,
/// and PostgreSQL skips it while it does not exist.
pub const SEARCH_PATH: &str = "\"$user\",public,alpha";

/// Connect to `database` over TLS, always: the server certificate must be signed by
/// `ssl_root_cert` and match `host` (libpq `verify-full`), also on localhost. The options
/// are built field by field, never as a URL, so no error message can contain the password.
pub async fn connect(
    config: &DatabaseConfig,
    password: &SecretString,
    database: &str,
    pool_size: u32,
) -> Result<DatabaseConnection, DbErr> {
    let Some(root_cert) = &config.ssl_root_cert else {
        return Err(DbErr::Custom(
            "server.database.ssl_root_cert is not set: the connection to PostgreSQL must use TLS \
             (see --db-tls-init)"
                .to_owned(),
        ));
    };
    if !root_cert.is_file() {
        return Err(DbErr::Custom(format!(
            "server.database.ssl_root_cert {} does not exist or cannot be read",
            root_cert.display()
        )));
    }
    let options = PgConnectOptions::new()
        .host(&config.host)
        .port(config.port)
        .username(&config.username)
        .password(password.expose())
        .database(database)
        .ssl_mode(PgSslMode::VerifyFull)
        .ssl_root_cert(root_cert)
        .options([("search_path", SEARCH_PATH)])
        .disable_statement_logging();
    let pool = PgPoolOptions::new()
        .max_connections(pool_size.max(1))
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(30))
        .connect_with(options)
        .await
        .map_err(|err| DbErr::Custom(format!("cannot connect to PostgreSQL at {}:{}: {err}", config.host, config.port)))?;
    Ok(DatabaseConnection::from(pool))
}
