#[derive(Clone, Debug, clap::Args)]
pub struct Limits {
    #[arg(long, default_value_t = 2 * 1024 * 1024)]
    pub max_manifest_bytes: usize,
    #[arg(long, default_value_t = 128)]
    pub max_pending_plans: usize,
    #[arg(long, default_value_t = 16)]
    pub max_concurrent_uploads: usize,
    #[arg(long, default_value_t = 10 * 1024 * 1024 * 1024)]
    pub max_temporary_bytes: u64,
    #[arg(long, default_value_t = 3600)]
    pub plan_ttl_seconds: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pending_plans: 128,
            max_manifest_bytes: 2 * 1024 * 1024,
            max_concurrent_uploads: 16,
            max_temporary_bytes: 10 * 1024 * 1024 * 1024,
            plan_ttl_seconds: 3600,
        }
    }
}

impl Limits {
    pub fn validate(&self) -> std::io::Result<()> {
        if self.max_manifest_bytes == 0
            || self.max_pending_plans == 0
            || self.max_concurrent_uploads == 0
            || self.max_temporary_bytes == 0
            || self.plan_ttl_seconds == 0
            || tokio::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(self.plan_ttl_seconds))
                .is_none()
        {
            return Err(std::io::Error::other(
                "resource limits must be positive and TTL representable",
            ));
        }
        Ok(())
    }
}
