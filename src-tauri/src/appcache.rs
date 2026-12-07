//! Short-lived cache for the merged application list.
//! `all_apps_raw()` probes every exe and is called repeatedly by state building.
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type Apps = Vec<crate::registry::AppDef>;
static CACHE: OnceLock<Mutex<Option<(Instant, Apps)>>> = OnceLock::new();

pub fn all_apps_raw() -> Apps {
    let mut cached = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, apps)) = cached.as_ref() {
        if at.elapsed() < Duration::from_secs(3) {
            return apps.clone();
        }
    }
    let apps = crate::registry::all_apps_raw_uncached();
    *cached = Some((Instant::now(), apps.clone()));
    apps
}

pub fn invalidate() {
    if let Some(cache) = CACHE.get() {
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}
