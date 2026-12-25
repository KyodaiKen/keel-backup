//! pg_dump capture for PostgreSQL sources.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use super::proc::as_user;

pub(crate) struct PgDumpConfig<'a> {
    pub database: &'a str,
    pub user: Option<&'a str>,
    pub host: Option<&'a str>,
    pub port: Option<u16>,
    /// OS user to run pg_dump as (via `runuser`).
    pub run_as: Option<&'a str>,
    /// Output dump file.
    pub out: &'a Path,
}

/// `pg_dump -Fc -f <out> [-U user] [-h host] [-p port] <db>` — custom-format
/// (self-compressing, sectioned) dump. The artifact is the portable form;
/// restore with `pg_restore`.
pub(crate) fn pg_dump(cfg: &PgDumpConfig) -> Result<u64> {
    let mut args: Vec<String> = vec!["-Fc".into(), "-f".into(), cfg.out.to_string_lossy().to_string()];
    if let Some(u) = cfg.user {
        args.push("-U".into());
        args.push(u.into());
    }
    if let Some(h) = cfg.host {
        args.push("-h".into());
        args.push(h.into());
    }
    if let Some(p) = cfg.port {
        args.push("-p".into());
        args.push(p.to_string());
    }
    args.push(cfg.database.into());

    let (bin, pre) = as_user("pg_dump", cfg.run_as);
    let o = Command::new(&bin)
        .args(&pre)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to spawn pg_dump (database {})", cfg.database))?;
    if !o.status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "`pg_dump {}` failed ({}): {}",
            cfg.database,
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let size = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(cfg.out);
        bail!("pg_dump produced an empty dump (database {})", cfg.database);
    }
    Ok(size)
}
