use std::env;

pub struct Config {
    pub host: String,
    pub port: u16,
    pub mongodb_uri: String,
    pub mongodb_database: String,
    pub gatekeeper_url: String,
    pub hookrelay_shared_secret: String,
}

impl Config {
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let host = env::var("APP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());

        let port: u16 = env::var("APP_PORT")
            .unwrap_or_else(|_| "8000".to_string())
            .parse()?;

        let mongodb_uri =
            env::var("MONGODB_URI").unwrap_or_else(|_| "mongodb://127.0.0.1:27017".to_string());

        let mongodb_database =
            env::var("MONGODB_DATABASE").unwrap_or_else(|_| "orderrecon".to_string());

        let gatekeeper_url =
            env::var("GATEKEEPER_URL").map_err(|_| "GATEKEEPER_URL must be configured")?;
        let gatekeeper_url = gatekeeper_url.trim_end_matches('/').to_string();

        if !(gatekeeper_url.starts_with("http://") || gatekeeper_url.starts_with("https://")) {
            return Err("GATEKEEPER_URL must start with http:// or https://".into());
        }

        let hookrelay_shared_secret = env::var("HOOKRELAY_SHARED_SECRET")
            .map_err(|_| "HOOKRELAY_SHARED_SECRET must be configured")?;

        if hookrelay_shared_secret.trim().is_empty() {
            return Err("HOOKRELAY_SHARED_SECRET must not be empty".into());
        }

        Ok(Self {
            host,
            port,
            mongodb_uri,
            mongodb_database,
            gatekeeper_url,
            hookrelay_shared_secret,
        })
    }
}
