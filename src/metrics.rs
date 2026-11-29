//! pasters' own metrics, through the global meter (Logfire's provider, which neon's reader
//! is attached to; a no-op before it's configured, as in tests). Attributes are small fixed
//! sets: the paste's kind, how it was viewed, why it was refused. Never ids, IPs or contents.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, Meter, ObservableGauge};

use crate::Kind;

/// How often the data dir is walked for `pasters.storage.*`. In between, stores and
/// deletes adjust the totals.
const STORAGE_SCAN_EVERY: Duration = Duration::from_secs(300);

fn meter() -> Meter {
    opentelemetry::global::meter("pasters")
}

struct Instruments {
    created: Counter<u64>,
    size: Histogram<u64>,
    rejected: Counter<u64>,
    viewed: Counter<u64>,
    deleted: Counter<u64>,
}

static M: LazyLock<Instruments> = LazyLock::new(|| {
    let m = meter();
    Instruments {
        created: m
            .u64_counter("pasters.pastes.created")
            .with_unit("{paste}")
            .with_description("Pastes stored, by kind, outcome (stored or truncated) and source.")
            .build(),
        size: m
            .u64_histogram("pasters.paste.size")
            .with_unit("By")
            .with_description("Size of each stored paste.")
            .with_boundaries(vec![
                256.0, 1024.0, 4096.0, 16384.0, 65536.0, 131072.0, 262144.0, 1048576.0, 4194304.0,
                16777216.0,
            ])
            .build(),
        rejected: m
            .u64_counter("pasters.pastes.rejected")
            .with_unit("{paste}")
            .with_description("Uploads refused, by reason (rate_limited is the rate limiter).")
            .build(),
        viewed: m
            .u64_counter("pasters.pastes.viewed")
            .with_unit("{paste}")
            .with_description(
                "Pastes served, by kind and view (raw, markdown source, rendered markdown, image).",
            )
            .build(),
        deleted: m
            .u64_counter("pasters.pastes.deleted")
            .with_unit("{paste}")
            .with_description("Pastes deleted, by kind.")
            .build(),
    }
});

fn kind(k: Kind) -> KeyValue {
    KeyValue::new(
        "paste.kind",
        match k {
            Kind::Text => "text",
            Kind::Png => "png",
            Kind::Jpeg => "jpeg",
        },
    )
}

/// `via` is one of the fixed `paste.via` values (`api`, `web`, the upload script's tags).
pub fn paste_created(k: Kind, bytes: usize, truncated: bool, via: &'static str) {
    let outcome = if truncated { "truncated" } else { "stored" };
    M.created.add(
        1,
        &[
            kind(k),
            KeyValue::new("outcome", outcome),
            KeyValue::new("paste.via", via),
        ],
    );
    M.size.record(bytes as u64, &[kind(k)]);
    STORAGE.add(k, bytes as i64, 1);
}

/// `reason`: `unsupported`, `empty`, `too_large`, `aborted`, `rate_limited`, `error`.
pub fn paste_rejected(reason: &'static str) {
    M.rejected.add(1, &[KeyValue::new("reason", reason)]);
}

/// How a paste was served, for `paste.view`.
pub fn view_of(k: Kind, is_md: bool, html: bool) -> &'static str {
    match (k, is_md, html) {
        (Kind::Png | Kind::Jpeg, _, _) => "image",
        (Kind::Text, true, true) => "markdown_html",
        (Kind::Text, true, false) => "markdown_raw",
        (Kind::Text, false, _) => "raw",
    }
}

pub fn paste_viewed(k: Kind, view: &'static str) {
    M.viewed
        .add(1, &[kind(k), KeyValue::new("paste.view", view)]);
}

pub fn paste_deleted(k: Kind, bytes: u64) {
    M.deleted.add(1, &[kind(k)]);
    STORAGE.add(k, -(bytes as i64), -1);
}

/// Bytes and paste counts per kind in the data dir: a walk every [`STORAGE_SCAN_EVERY`],
/// adjusted by each store and delete in between.
struct Storage {
    bytes: [AtomicI64; 3],
    count: [AtomicI64; 3],
}

static STORAGE: Storage = Storage {
    bytes: [AtomicI64::new(0), AtomicI64::new(0), AtomicI64::new(0)],
    count: [AtomicI64::new(0), AtomicI64::new(0), AtomicI64::new(0)],
};

impl Storage {
    fn add(&self, k: Kind, bytes: i64, count: i64) {
        let i = k as usize;
        self.bytes[i].fetch_add(bytes, Ordering::Relaxed);
        self.count[i].fetch_add(count, Ordering::Relaxed);
    }

    fn set(&self, totals: &Totals) {
        for i in 0..3 {
            self.bytes[i].store(totals.bytes[i] as i64, Ordering::Relaxed);
            self.count[i].store(totals.count[i] as i64, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Default, PartialEq)]
struct Totals {
    bytes: [u64; 3],
    count: [u64; 3],
}

/// Adds up the pastes in `dir` (`<id>.txt|png|jpg`; anything else is ignored).
fn scan(dir: &Path) -> std::io::Result<Totals> {
    let mut t = Totals::default();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(ext) = name
            .to_str()
            .and_then(|n| n.rsplit_once('.'))
            .map(|(_, e)| e)
        else {
            continue;
        };
        let Some(k) = Kind::ALL.into_iter().find(|k| k.ext() == ext) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() {
            t.bytes[k as usize] += meta.len();
            t.count[k as usize] += 1;
        }
    }
    Ok(t)
}

#[allow(dead_code)]
struct StorageHandles {
    bytes: ObservableGauge<u64>,
    count: ObservableGauge<u64>,
}

static STORAGE_HANDLES: std::sync::OnceLock<StorageHandles> = std::sync::OnceLock::new();

/// Registers `pasters.storage.usage` / `pasters.storage.pastes` and starts the periodic walk
/// of `dir`. Call once, after Logfire is configured, inside the Tokio runtime; only when
/// metrics are being sent, so nothing walks the dir for nobody.
pub fn start_storage(dir: PathBuf) {
    if STORAGE_HANDLES.get().is_some() {
        return;
    }
    let observe = |of: fn(usize) -> i64| {
        move |o: &dyn opentelemetry::metrics::AsyncInstrument<u64>| {
            for k in Kind::ALL {
                o.observe(of(k as usize).max(0) as u64, &[kind(k)]);
            }
        }
    };
    let m = meter();
    let handles = StorageHandles {
        bytes: m
            .u64_observable_gauge("pasters.storage.usage")
            .with_unit("By")
            .with_description("Bytes of pastes in the data dir, by kind.")
            .with_callback(observe(|i| STORAGE.bytes[i].load(Ordering::Relaxed)))
            .build(),
        count: m
            .u64_observable_gauge("pasters.storage.pastes")
            .with_unit("{paste}")
            .with_description("Pastes in the data dir, by kind.")
            .with_callback(observe(|i| STORAGE.count[i].load(Ordering::Relaxed)))
            .build(),
    };
    let _ = STORAGE_HANDLES.set(handles);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(STORAGE_SCAN_EVERY);
        loop {
            tick.tick().await;
            let d = dir.clone();
            match tokio::task::spawn_blocking(move || scan(&d)).await {
                Ok(Ok(totals)) => STORAGE.set(&totals),
                Ok(Err(e)) => tracing::warn!(error = %e, "could not add up the data dir"),
                Err(_) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views() {
        assert_eq!(view_of(Kind::Png, true, true), "image");
        assert_eq!(view_of(Kind::Jpeg, false, false), "image");
        assert_eq!(view_of(Kind::Text, true, true), "markdown_html");
        assert_eq!(view_of(Kind::Text, true, false), "markdown_raw");
        assert_eq!(view_of(Kind::Text, false, true), "raw");
    }

    #[test]
    fn scan_counts_pastes_by_kind() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("abc123.txt"), "hello").unwrap();
        std::fs::write(dir.path().join("def456.txt"), "hi").unwrap();
        std::fs::write(dir.path().join("ghi789.png"), [0u8; 10]).unwrap();
        std::fs::write(dir.path().join("jkl012.jpg"), [0u8; 7]).unwrap();
        std::fs::write(dir.path().join("notes.bin"), [0u8; 99]).unwrap();
        std::fs::write(dir.path().join("README"), "x").unwrap();
        std::fs::create_dir(dir.path().join("sub.txt")).unwrap();
        let t = scan(dir.path()).unwrap();
        assert_eq!(
            t,
            Totals {
                bytes: [7, 10, 7],
                count: [2, 1, 1],
            }
        );
    }
}
