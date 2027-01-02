//! Every key of the configuration file: its type, whether it holds a secret, and its value.

use anyhow::{Context, Result};

use super::{Config, Overrides};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Bool,
    Number,
    List,
}

/// How a secret is hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Secret {
    /// A key or passphrase: all of it.
    Key,
    /// A PostgreSQL connection URL: its password.
    Url,
}

#[derive(Debug)]
pub struct Key {
    /// `section.key`, as in the config file.
    pub name: &'static str,
    pub kind: Kind,
    pub secret: Option<Secret>,
}

const fn key(name: &'static str, kind: Kind) -> Key {
    Key {
        name,
        kind,
        secret: None,
    }
}

const fn secret(name: &'static str, secret: Secret) -> Key {
    Key {
        name,
        kind: Kind::Text,
        secret: Some(secret),
    }
}

use Kind::{Bool, List, Number, Text};

pub const KEYS: &[Key] = &[
    key("server.bind", Text),
    key("server.sql_console", Bool),
    key("server.sql_console_writes", Bool),
    key("server.sql_console_role", Text),
    secret("server.sql_console_url", Secret::Url),
    key("server.compression", Bool),
    key("server.dev", Bool),
    key("server.metrics_bind", Text),
    key("server.http_ca_file", Text),
    key("server.oauth2_allow_hosts", List),
    secret("server.encryption_key", Secret::Key),
    key("server.realtime_max_connections", Number),
    key("server.realtime_max_connections_per_ip", Number),
    key("server.realtime_idle_timeout_seconds", Number),
    key("server.realtime_max_timeout_seconds", Number),
    key("server.request_body_timeout_seconds", Number),
    key("server.request_body_min_bytes_per_second", Number),
    key("server.response_write_timeout_seconds", Number),
    secret("database.url", Secret::Url),
    key("database.max_connections", Number),
    secret("database.listen_url", Secret::Url),
    key("database.statement_timeout", Number),
    key("database.ca_file", Text),
    key("database.job_connections", Number),
    key("storage.path", Text),
    key("storage.s3_allow_hosts", List),
    key("backups.path", Text),
    secret("backups.encryption_key", Secret::Key),
    key("backups.recipient", Text),
    key("hooks.dir", Text),
    key("hooks.pool_size", Number),
    key("hooks.watch", Bool),
    key("hooks.timeout_seconds", Number),
    key("hooks.memory_limit_mb", Number),
    key("hooks.guard_http", Bool),
    key("hooks.db_wait_seconds", Number),
    key("hooks.files_dir", Text),
    key("hooks.allow_hosts", List),
    key("migrations.dir", Text),
    key("migrations.automigrate", Bool),
    key("projects.path", Text),
    key("projects.max_connections", Number),
    key("security.profile", Text),
    key("security.tls_key_exchange", Text),
    key("security.require_backup_encryption", Bool),
    key("security.password_hash", Text),
    key("security.argon2_memory_mib", Number),
    key("security.argon2_iterations", Number),
    key("security.argon2_parallelism", Number),
];

pub fn find(name: &str) -> Result<&'static Key> {
    // (`key=value` typed as one word: the value may be a secret, and isn't repeated)
    let name = name.split('=').next().unwrap_or(name);
    KEYS.iter().find(|k| k.name == name).with_context(|| {
        format!("there is no setting {name:?} (`slonbase config show` lists them all)")
    })
}

impl Key {
    pub fn section_and_key(&self) -> (&'static str, &'static str) {
        self.name.split_once('.').unwrap_or(("", self.name))
    }

    /// `text`, typed on the command line, as this key's TOML value.
    pub fn parse(&self, text: &str) -> Result<toml_edit::Value> {
        let name = self.name;
        Ok(match self.kind {
            Kind::Text => text.into(),
            Kind::Bool => match text {
                "true" => true.into(),
                "false" => false.into(),
                _ => anyhow::bail!("{name} is true or false"),
            },
            Kind::Number => text
                .parse::<u32>()
                .map(|n| i64::from(n).into())
                .ok()
                .with_context(|| format!("{name} is a whole number"))?,
            Kind::List => text
                .parse::<toml_edit::Value>()
                .ok()
                .filter(toml_edit::Value::is_array)
                .with_context(|| format!(r#"{name} is a list, such as ["a", "b"]"#))?,
        })
    }

    /// The value in effect: the configured one, or what slonbase uses without one. `None` when
    /// there is none.
    pub fn value(&self, config: &Config) -> Result<Option<toml::Value>> {
        let (section, key) = self.section_and_key();
        let written = toml::Table::try_from(config)?;
        if let Some(value) = written.get(section).and_then(|s| s.get(key)) {
            return Ok(Some(value.clone()));
        }
        self.unwritten(config)
    }

    /// The value of a key that a written file leaves out.
    fn unwritten(&self, config: &Config) -> Result<Option<toml::Value>> {
        let security = &config.security;
        let (memory_kib, passes, lanes) = security.argon2_params();
        let number = |n: u64| i64::try_from(n).map(toml::Value::Integer);
        let server = super::ServerConfig::default();
        Ok(Some(match self.name {
            "security.profile" => security.profile.as_str().into(),
            "security.tls_key_exchange" => toml::Value::try_from(security.key_exchange())?,
            "security.require_backup_encryption" => security.backup_encryption_required().into(),
            "security.password_hash" => toml::Value::try_from(security.password_hash())?,
            "security.argon2_memory_mib" => number(u64::from(memory_kib / 1024))?,
            "security.argon2_iterations" => number(u64::from(passes))?,
            "security.argon2_parallelism" => number(u64::from(lanes))?,
            "database.job_connections" => number(config.database.job_reserve() as u64)?,
            "server.compression" => server.compression.into(),
            "server.request_body_timeout_seconds" => number(server.request_body_timeout_seconds)?,
            "server.request_body_min_bytes_per_second" => {
                number(server.request_body_min_bytes_per_second)?
            }
            "server.response_write_timeout_seconds" => {
                number(server.response_write_timeout_seconds)?
            }
            _ => match self.kind {
                Kind::Bool => false.into(),
                Kind::Number => 0.into(),
                Kind::List => toml::Value::Array(Vec::new()),
                Kind::Text => return Ok(None),
            },
        }))
    }

    /// `value` with its secret hidden.
    pub fn masked(&self, value: toml::Value) -> toml::Value {
        match (self.secret, value) {
            (Some(Secret::Key), _) => MASK.into(),
            (Some(Secret::Url), toml::Value::String(url)) => mask_url(&url).into(),
            (_, value) => value,
        }
    }
}

const MASK: &str = "********";

/// A connection URL without its passwords. Anything that isn't a URL (`host=… password=…`) is
/// hidden whole, and so is a URL where what is a password and what isn't could be read two
/// ways: the driver ends the password at the first `@`, whatever follows.
fn mask_url(url: &str) -> String {
    let Some((scheme, rest)) = url
        .split_once("://")
        .filter(|(scheme, _)| matches!(*scheme, "postgres" | "postgresql"))
    else {
        return MASK.to_string();
    };
    let (user, host) = match rest.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, rest),
    };
    if user.is_some_and(|user| user.contains(['/', '?', '#', '=', '&', '@'])) {
        return MASK.to_string();
    }
    // a password with an `&` in it goes on past its parameter
    if let Some((_, query)) = host.split_once('?')
        && query.to_ascii_lowercase().contains("pass")
        && query.split('&').any(|parameter| !parameter.contains('='))
    {
        return MASK.to_string();
    }
    let user = match user {
        Some(user) => match user.split_once(':') {
            Some((name, _)) => format!("{name}:{MASK}@"),
            None => format!("{user}@"),
        },
        None => String::new(),
    };
    let host = match host.split_once('?') {
        Some((before, query)) => {
            let query: Vec<String> = query.split('&').map(mask_parameter).collect();
            format!("{before}?{}", query.join("&"))
        }
        None => host.to_string(),
    };
    format!("{scheme}://{user}{host}")
}

fn mask_parameter(parameter: &str) -> String {
    let Some((name, _)) = parameter.split_once('=') else {
        return parameter.to_string();
    };
    // (the name may be percent-encoded: `pass%77ord` is a password too)
    let decoded = percent_encoding::percent_decode_str(name).decode_utf8_lossy();
    if decoded.to_ascii_lowercase().contains("password") {
        format!("{name}={MASK}")
    } else {
        parameter.to_string()
    }
}

/// The keys a flag or an environment variable set in this run.
pub fn overridden(overrides: &Overrides) -> Vec<&'static str> {
    // (every field is named, so that a new one has to be listed here)
    let Overrides {
        bind,
        metrics_bind,
        http_ca_file,
        database_url,
        database_listen_url,
        max_connections,
        ca_file,
        storage_path,
        backups_path,
        backups_encryption_key,
        backups_recipient,
        encryption_key,
        sql_console,
        sql_console_writes,
        sql_console_role,
        sql_console_url,
        compression,
        dev,
        hooks_dir,
        hooks_pool_size,
        hooks_watch,
        hooks_timeout,
        hooks_memory,
        migrations_dir,
        automigrate,
        projects_path,
        security_profile,
        tls_key_exchange,
        require_backup_encryption,
        password_hash,
    } = overrides;
    [
        ("server.bind", bind.is_some()),
        ("server.metrics_bind", metrics_bind.is_some()),
        ("server.http_ca_file", http_ca_file.is_some()),
        ("database.url", database_url.is_some()),
        ("database.listen_url", database_listen_url.is_some()),
        ("database.max_connections", max_connections.is_some()),
        ("database.ca_file", ca_file.is_some()),
        ("storage.path", storage_path.is_some()),
        ("backups.path", backups_path.is_some()),
        ("backups.encryption_key", backups_encryption_key.is_some()),
        ("backups.recipient", backups_recipient.is_some()),
        ("server.encryption_key", encryption_key.is_some()),
        ("server.sql_console", sql_console.is_some()),
        ("server.sql_console_writes", sql_console_writes.is_some()),
        ("server.sql_console_role", sql_console_role.is_some()),
        ("server.sql_console_url", sql_console_url.is_some()),
        ("server.compression", compression.is_some()),
        ("server.dev", dev.is_some()),
        ("hooks.dir", hooks_dir.is_some()),
        ("hooks.pool_size", hooks_pool_size.is_some()),
        ("hooks.watch", hooks_watch.is_some()),
        ("hooks.timeout_seconds", hooks_timeout.is_some()),
        ("hooks.memory_limit_mb", hooks_memory.is_some()),
        ("migrations.dir", migrations_dir.is_some()),
        ("migrations.automigrate", automigrate.is_some()),
        ("projects.path", projects_path.is_some()),
        ("security.profile", security_profile.is_some()),
        ("security.tls_key_exchange", tls_key_exchange.is_some()),
        (
            "security.require_backup_encryption",
            require_backup_encryption.is_some(),
        ),
        ("security.password_hash", password_hash.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;

    /// A configuration with every field set to something that is written. It names every
    /// field, so a new one fails to compile here until it is listed in [`KEYS`].
    fn everything() -> Config {
        let text = || Some("x".to_string());
        Config {
            server: ServerConfig {
                bind: "a:1".into(),
                sql_console: true,
                sql_console_writes: true,
                sql_console_role: text(),
                sql_console_url: text(),
                compression: false,
                dev: true,
                metrics_bind: text(),
                http_ca_file: Some("x".into()),
                oauth2_allow_hosts: vec!["x".into()],
                encryption_key: text(),
                realtime_max_connections: 1,
                realtime_max_connections_per_ip: 1,
                realtime_idle_timeout_seconds: 1,
                realtime_max_timeout_seconds: 1,
                request_body_timeout_seconds: 1,
                request_body_min_bytes_per_second: 1,
                response_write_timeout_seconds: 1,
            },
            database: DatabaseConfig {
                url: text(),
                max_connections: 1,
                listen_url: text(),
                statement_timeout: 1,
                ca_file: Some("x".into()),
                job_connections: Some(1),
                dbname: None,
                user: None,
            },
            storage: StorageConfig {
                path: "x".into(),
                s3_allow_hosts: vec!["x".into()],
            },
            backups: BackupsConfig {
                path: "x".into(),
                encryption_key: text(),
                recipient: text(),
            },
            hooks: HooksConfig {
                dir: "x".into(),
                pool_size: 1,
                watch: false,
                timeout_seconds: 1,
                memory_limit_mb: 1,
                guard_http: true,
                db_wait_seconds: 1,
                files_dir: Some("x".into()),
                allow_hosts: vec!["x".into()],
            },
            migrations: MigrationsConfig {
                dir: "x".into(),
                automigrate: true,
            },
            projects: ProjectsConfig {
                path: "x".into(),
                max_connections: 1,
            },
            security: SecurityConfig {
                profile: SecurityProfile::Hardened,
                tls_key_exchange: Some(crate::tls::KeyExchange::Classical),
                require_backup_encryption: Some(true),
                password_hash: Some(PasswordHash::Bcrypt),
                argon2_memory_mib: Some(1),
                argon2_iterations: Some(1),
                argon2_parallelism: Some(1),
            },
        }
    }

    #[test]
    fn the_list_has_every_key_of_the_file_with_its_type() {
        let written = toml::Table::try_from(everything()).unwrap();
        let mut found = Vec::new();
        for (section, keys) in &written {
            for (key, value) in keys.as_table().unwrap() {
                let name = format!("{section}.{key}");
                let kind = match value {
                    toml::Value::String(_) => Text,
                    toml::Value::Boolean(_) => Bool,
                    toml::Value::Integer(_) => Number,
                    toml::Value::Array(_) => List,
                    other => panic!("{name}: {other:?}"),
                };
                assert_eq!(find(&name).unwrap().kind, kind, "{name}");
                found.push(name);
            }
        }
        let mut listed: Vec<String> = KEYS.iter().map(|k| k.name.to_string()).collect();
        found.sort();
        listed.sort();
        assert_eq!(found, listed);
    }

    #[test]
    fn passwords_are_hidden_wherever_a_url_has_them() {
        for (url, shown) in [
            (
                "postgres://u:pw@h:5432/db",
                "postgres://u:********@h:5432/db",
            ),
            // (the driver ends the password at the first `@`: where that could be another
            // one than here, nothing is shown)
            ("postgresql://u:p@ss/w?d@h/db", "********"),
            ("postgres://h/db?user=u&password=p@SECRET", "********"),
            ("postgres://u@h/db?password=SECRET@x", "********"),
            ("postgres://h:5432/db?user=u&password=pa@SECRET", "********"),
            ("postgres://h/db?password=ab&cd", "********"),
            ("postgres://u@h/db", "postgres://u@h/db"),
            ("postgres://h/db", "postgres://h/db"),
            (
                "postgres://h/db?user=u&password=pw&sslmode=require",
                "postgres://h/db?user=u&password=********&sslmode=require",
            ),
            (
                "postgres://h/db?pass%77ord=pw",
                "postgres://h/db?pass%77ord=********",
            ),
            ("host=h user=u password=pw", "********"),
            ("mysql://u:pw@h/db", "********"),
        ] {
            assert_eq!(mask_url(url), shown, "{url}");
        }
    }
}
