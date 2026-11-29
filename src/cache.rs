use std::io::Write as _;
use std::path::PathBuf;
use std::time::SystemTime;

use axum::body::Bytes;
use moka::future::Cache;

/// A rendered Markdown page, kept in both plain and gzip form.
#[derive(Clone)]
pub struct Page {
    pub plain: Bytes,
    pub gzip: Bytes,
}

impl Page {
    /// Compress once, on the caller's blocking thread.
    pub fn new(html: String) -> std::io::Result<Self> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        encoder.write_all(html.as_bytes())?;
        let gzip = encoder.finish()?;
        Ok(Self {
            plain: Bytes::from(html.into_bytes()),
            gzip: Bytes::from(gzip),
        })
    }

    fn weight(&self) -> u32 {
        u32::try_from(self.plain.len() + self.gzip.len()).unwrap_or(u32::MAX)
    }
}

/// A rendered page is valid only for this file version and template.
#[derive(Clone, Hash, PartialEq, Eq)]
pub struct Key {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub template: u64,
}

pub type PageCache = Cache<Key, Page>;

/// A cache limited by the total bytes of the plain and gzip copies it holds.
pub fn new_cache(max_bytes: u64) -> PageCache {
    Cache::builder()
        .max_capacity(max_bytes)
        .weigher(|_, page: &Page| page.weight())
        .build()
}
