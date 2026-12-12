//! Free-space measurement, growth trend, and the scan trigger.
use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::util::gb;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sample {
    pub ts: String,
    pub free: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Growth {
    pub window_hours: f64,
    /// Positive = the disk is filling up.
    pub consumed_per_day_gb: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_to_full: Option<f64>,
}

/// The volume we watch: `/` on Unix, the system drive on Windows.
pub fn root() -> String {
    if cfg!(windows) {
        format!(
            "{}\\",
            std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
        )
    } else {
        "/".into()
    }
}

/// How often the tray and the review window re-read free space, so the two
/// show the same "now" (at most this far apart).
pub const LIVE_REFRESH: std::time::Duration = std::time::Duration::from_secs(30);

/// (available-to-user bytes, total bytes)
#[cfg(unix)]
pub fn usage(path: &str) -> Result<(u64, u64)> {
    let c = std::ffi::CString::new(path)?;
    // SAFETY: statvfs fills a zeroed POD struct; c is a valid NUL-terminated string.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let frsize = s.f_frsize as u64;
    Ok((s.f_bavail as u64 * frsize, s.f_blocks as u64 * frsize))
}

#[cfg(windows)]
pub fn usage(path: &str) -> Result<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: wide is NUL-terminated; out-pointers are valid u64s.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((avail, total))
}

/// Consumption rate over the samples (oldest first) and projected days to full.
/// Needs at least an hour of data.
pub fn growth(samples: &[(DateTime<FixedOffset>, u64)]) -> Option<Growth> {
    let (first, last) = (samples.first()?, samples.last()?);
    let secs = (last.0 - first.0).num_seconds() as f64;
    if samples.len() < 2 || secs < 3600.0 {
        return None;
    }
    let days = secs / 86400.0;
    let per_day = (first.1 as f64 - last.1 as f64) / days;
    let round = |x: f64, p: f64| (x * p).round() / p;
    Some(Growth {
        window_hours: round(days * 24.0, 10.0),
        consumed_per_day_gb: round(per_day / 1e9, 100.0),
        days_to_full: (per_day > 0.0).then(|| round(last.1 as f64 / per_day, 10.0)),
    })
}

/// Why we should scan now, or `None` to stay quiet.
pub fn should_scan(
    cfg: &Config,
    free: u64,
    has_pending: bool,
    force: bool,
    hours_since_last_scan: Option<f64>,
    trend: Option<&Growth>,
) -> Option<String> {
    if force {
        return Some("forced".into());
    }
    if has_pending {
        return None; // one open proposal at a time; don't nag
    }
    let since = hours_since_last_scan.unwrap_or(f64::INFINITY);
    if since < cfg.scan_cooldown_hours {
        return None;
    }
    if (free as f64) < cfg.min_free_gb * 1e9 {
        return Some(format!(
            "low free space ({} < {}GB)",
            gb(free as f64),
            cfg.min_free_gb
        ));
    }
    if let Some(d) = trend.and_then(|t| t.days_to_full)
        && d < cfg.days_to_full_trigger
    {
        return Some(format!("disk projected full in {d} days"));
    }
    if cfg.daily_scan && since >= 24.0 {
        return Some("daily scan".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn growth_rate() {
        let t0 = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .unwrap();
        let g = growth(&[
            (t0, 100_000_000_000),
            (t0 + chrono::Duration::hours(12), 95_000_000_000),
        ])
        .unwrap();
        assert_eq!(g.consumed_per_day_gb, 10.0);
        assert_eq!(g.days_to_full, Some(9.5));
        assert!(growth(&[(t0, 1), (t0 + chrono::Duration::minutes(10), 1)]).is_none());
    }

    #[test]
    fn triggers() {
        let c = Config::default();
        let (low, ok) = (10_000_000_000, 500_000_000_000);
        assert_eq!(should_scan(&c, low, true, false, None, None), None);
        assert_eq!(
            should_scan(&c, low, true, true, None, None).as_deref(),
            Some("forced")
        );
        assert!(
            should_scan(&c, low, false, false, None, None)
                .unwrap()
                .contains("low free")
        );
        assert_eq!(
            should_scan(&c, low, false, false, Some(1.0), None),
            None,
            "cooldown"
        );
        let filling = Growth {
            days_to_full: Some(3.0),
            ..Default::default()
        };
        assert!(
            should_scan(&c, ok, false, false, Some(7.0), Some(&filling))
                .unwrap()
                .contains("projected")
        );
        assert_eq!(should_scan(&c, ok, false, false, Some(7.0), None), None);
        assert_eq!(
            should_scan(&c, ok, false, false, Some(25.0), None).as_deref(),
            Some("daily scan")
        );
    }

    #[test]
    fn measures_root() {
        let (free, total) = usage(&root()).unwrap();
        assert!(total > 0 && free <= total);
    }
}
