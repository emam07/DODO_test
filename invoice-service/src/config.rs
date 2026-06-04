pub struct Config {
    pub database_url: String,
    pub psp_base_url: String,
    pub port: u16,
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            database_url: std::env::var("DATABASE_URL")
                .expect("DATABASE_URL must be set"),
            psp_base_url: std::env::var("PSP_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:3001".into()),
            port: std::env::var("PORT")
                .unwrap_or_else(|_| "3000".into())
                .parse()
                .expect("PORT must be a number"),
        }
    }
}
