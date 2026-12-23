//! Console configuration from the environment. A missing required value
//! fails startup with a message that names the variable to set.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub scopes: String,
}

pub enum AuthMode {
    Oidc(OidcConfig),
    /// Local development only: every request is the same administrator.
    Disabled {
        email: String,
    },
}

pub struct Config {
    /// The address people open the console at, without a trailing slash.
    /// Webhook URLs and the OIDC redirect are built from it.
    pub public_url: String,
    pub secret_key: [u8; 32],
    pub database_url: String,
    pub port: u16,
    pub auth: AuthMode,
    /// Lowercase emails of the people who may change agent settings and see
    /// every team.
    pub admin_emails: Vec<String>,
    pub agent_binary: String,
    pub max_concurrent_reviews: usize,
    pub run_timeout: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Whether the configuration gives this email the administrator rights.
    pub fn is_admin(&self, email: &str) -> bool {
        match &self.auth {
            AuthMode::Disabled { email: developer } => developer == email,
            AuthMode::Oidc(_) => self.admin_emails.iter().any(|admin| admin == email),
        }
    }

    pub fn secure_cookies(&self) -> bool {
        self.public_url.starts_with("https://")
    }
}

impl Config {
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let require =
            |name: &str, hint: &str| get(name).ok_or_else(|| format!("{name} is not set; {hint}"));

        let public_url = require(
            "CONSOLE_PUBLIC_URL",
            "set it to the address people open the console at, e.g. https://pr-console.example.com",
        )?
        .trim_end_matches('/')
        .to_string();
        if !public_url.starts_with("https://") && !public_url.starts_with("http://") {
            return Err("CONSOLE_PUBLIC_URL must start with https:// or http://".into());
        }

        let key = require(
            "CONSOLE_SECRET_KEY",
            "generate one with `openssl rand -base64 32` and keep it: stored tokens are encrypted with it",
        )?;
        let secret_key: [u8; 32] = STANDARD
            .decode(&key)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or("CONSOLE_SECRET_KEY must be 32 bytes in base64; generate one with `openssl rand -base64 32`")?;

        let admin_emails: Vec<String> = get("CONSOLE_ADMIN_EMAILS")
            .unwrap_or_default()
            .split(',')
            .map(|email| email.trim().to_ascii_lowercase())
            .filter(|email| !email.is_empty())
            .collect();

        let no_auth =
            get("CONSOLE_DEV_NO_AUTH").is_some_and(|value| value.eq_ignore_ascii_case("true"));
        let auth = if no_auth {
            AuthMode::Disabled {
                email: get("CONSOLE_DEV_USER_EMAIL")
                    .unwrap_or_else(|| "dev@localhost".into())
                    .to_ascii_lowercase(),
            }
        } else {
            let hint = "set OIDC_ISSUER_URL, OIDC_CLIENT_ID and OIDC_CLIENT_SECRET from your identity provider";
            let issuer = require("OIDC_ISSUER_URL", hint)?
                .trim_end_matches('/')
                .to_string();
            // The ID token is trusted because it arrives over TLS straight
            // from the token endpoint, so a plain-HTTP issuer is refused.
            let local =
                issuer.starts_with("http://localhost") || issuer.starts_with("http://127.0.0.1");
            if !issuer.starts_with("https://") && !local {
                return Err("OIDC_ISSUER_URL must use https://".into());
            }
            if admin_emails.is_empty() {
                return Err("CONSOLE_ADMIN_EMAILS is not set; list the emails of the people who may change agent settings, separated by commas".into());
            }
            AuthMode::Oidc(OidcConfig {
                issuer,
                client_id: require("OIDC_CLIENT_ID", hint)?,
                client_secret: require("OIDC_CLIENT_SECRET", hint)?,
                scopes: get("OIDC_SCOPES").unwrap_or_else(|| "openid email profile".into()),
            })
        };

        let number = |name: &str, default: u64| -> Result<u64, String> {
            match get(name) {
                None => Ok(default),
                Some(value) => value
                    .parse::<u64>()
                    .ok()
                    .filter(|parsed| *parsed > 0)
                    .ok_or_else(|| format!("{name} must be a positive integer (got {value:?})")),
            }
        };

        Ok(Self {
            public_url,
            secret_key,
            database_url: get("DATABASE_URL")
                .unwrap_or_else(|| "sqlite://console.db?mode=rwc".into()),
            port: number("PORT", 3000)?
                .try_into()
                .map_err(|_| "PORT must be below 65536".to_string())?,
            auth,
            admin_emails,
            agent_binary: get("CONSOLE_PR_AGENT_BINARY").unwrap_or_else(|| "pr_agent".into()),
            max_concurrent_reviews: number("CONSOLE_MAX_CONCURRENT_REVIEWS", 2)? as usize,
            run_timeout: Duration::from_secs(number("CONSOLE_RUN_TIMEOUT_SECONDS", 1800)?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn load(vars: &[(&str, &str)]) -> Result<Config, String> {
        Config::from_lookup(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn missing_values_name_the_variable_to_set() {
        let error = load(&[]).err().unwrap();
        assert!(error.contains("CONSOLE_PUBLIC_URL"), "{error}");
        let error = load(&[("CONSOLE_PUBLIC_URL", "https://c.example.com")])
            .err()
            .unwrap();
        assert!(error.contains("openssl rand -base64 32"), "{error}");
    }

    #[test]
    fn sign_in_is_required_unless_explicitly_disabled() {
        let base = [
            ("CONSOLE_PUBLIC_URL", "https://c.example.com/"),
            ("CONSOLE_SECRET_KEY", KEY),
        ];
        let error = load(&base).err().unwrap();
        assert!(error.contains("OIDC_ISSUER_URL"), "{error}");

        let mut dev = base.to_vec();
        dev.push(("CONSOLE_DEV_NO_AUTH", "true"));
        let config = load(&dev).unwrap();
        assert_eq!(config.public_url, "https://c.example.com");
        assert!(matches!(config.auth, AuthMode::Disabled { .. }));
    }

    #[test]
    fn oidc_needs_https_and_named_administrators() {
        let mut vars = vec![
            ("CONSOLE_PUBLIC_URL", "https://c.example.com"),
            ("CONSOLE_SECRET_KEY", KEY),
            ("OIDC_ISSUER_URL", "http://idp.example.com"),
            ("OIDC_CLIENT_ID", "console"),
            ("OIDC_CLIENT_SECRET", "s"),
        ];
        assert!(load(&vars).err().unwrap().contains("https://"));
        vars[2] = ("OIDC_ISSUER_URL", "https://idp.example.com/");
        assert!(load(&vars).err().unwrap().contains("CONSOLE_ADMIN_EMAILS"));
        vars.push(("CONSOLE_ADMIN_EMAILS", " Ann@Example.com , bob@example.com"));
        let config = load(&vars).unwrap();
        assert_eq!(config.admin_emails, ["ann@example.com", "bob@example.com"]);
        let AuthMode::Oidc(oidc) = config.auth else {
            panic!("oidc mode")
        };
        assert_eq!(oidc.issuer, "https://idp.example.com");
    }
}
