use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

use image::{ImageFormat, RgbaImage};
use winit::event_loop::EventLoopProxy;

use crate::{
    UserEvent, gpu,
    loader::{self, Loaded},
};

const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const PREVIEW_MAX_EDGE: u32 = 2560;
const PREVIEW_MAX_BYTES: usize = 32 * 1024 * 1024;
const PREVIEW_SOURCE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub struct Preview {
    pub image: RgbaImage,
    pub dims: (u32, u32),
    pub format: Option<ImageFormat>,
    pub has_alpha: bool,
}

pub enum Cached {
    Full(Loaded),
    Preview(Preview),
}

struct Job {
    epoch: u64,
    paths: Vec<PathBuf>,
    shutdown: bool,
}

pub struct Prefetcher {
    cache: HashMap<PathBuf, Cached>,
    epoch: Arc<AtomicU64>,
    state: Arc<(Mutex<Job>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Prefetcher {
    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        Self::with_sink(move |job_epoch, path, cached| {
            let _ = proxy.send_event(UserEvent::Prefetched(job_epoch, path, cached));
        })
    }

    pub fn with_sink<F>(sink: F) -> Self
    where
        F: Fn(u64, PathBuf, Box<Cached>) + Send + 'static,
    {
        let epoch = Arc::new(AtomicU64::new(0));
        let state = Arc::new((
            Mutex::new(Job {
                epoch: 0,
                paths: Vec::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let worker_epoch = Arc::clone(&epoch);
        let worker_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("mithril-prefetch".into())
            .spawn(move || {
                let mut last_epoch = 0u64;
                loop {
                    let (job_epoch, paths) = {
                        let (lock, cvar) = &*worker_state;
                        let mut guard = lock.lock().unwrap();
                        while !guard.shutdown && guard.epoch == last_epoch {
                            guard = cvar.wait(guard).unwrap();
                        }
                        if guard.shutdown {
                            return;
                        }
                        last_epoch = guard.epoch;
                        (guard.epoch, guard.paths.clone())
                    };

                    for path in paths {
                        if worker_epoch.load(Ordering::Relaxed) != job_epoch {
                            break;
                        }
                        if prefetch_plan(&path) == PrefetchPlan::Skip {
                            continue;
                        }
                        if let Ok(loaded) = loader::load(&path) {
                            if worker_epoch.load(Ordering::Relaxed) != job_epoch {
                                break;
                            }
                            let cached = if loaded_bytes(&loaded) <= MAX_CACHE_BYTES {
                                Cached::Full(loaded)
                            } else {
                                let Some(preview) = into_preview(loaded) else {
                                    continue;
                                };
                                Cached::Preview(preview)
                            };
                            sink(job_epoch, path, Box::new(cached));
                        }
                    }
                }
            })
            .ok();

        Self {
            cache: HashMap::new(),
            epoch,
            state,
            handle,
        }
    }

    pub fn take(&mut self, path: &Path) -> Option<Cached> {
        self.cache.remove(path)
    }

    pub fn invalidate(&mut self, path: &Path) {
        self.cache.remove(path);
    }

    pub fn clear(&mut self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        self.cache.clear();
    }

    pub fn request(&mut self, targets: Vec<PathBuf>) {
        self.cache.retain(|k, _| targets.iter().any(|t| t == k));
        let missing: Vec<PathBuf> = targets
            .into_iter()
            .filter(|p| !self.cache.contains_key(p))
            .collect();
        let next_epoch = self.epoch.fetch_add(1, Ordering::Relaxed) + 1;
        if missing.is_empty() {
            return;
        }
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.epoch = next_epoch;
        guard.paths = missing;
        cvar.notify_one();
    }

    pub fn insert(&mut self, job_epoch: u64, path: PathBuf, cached: Cached) {
        if job_epoch == self.epoch.load(Ordering::Relaxed) && self.cache.len() < 2 {
            let fits = match &cached {
                Cached::Full(loaded) => loaded_bytes(loaded) <= MAX_CACHE_BYTES,
                Cached::Preview(preview) => preview.image.as_raw().len() <= PREVIEW_MAX_BYTES,
            };
            if fits {
                self.cache.insert(path, cached);
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        {
            let (lock, cvar) = &*self.state;
            let mut guard = lock.lock().unwrap();
            guard.shutdown = true;
            cvar.notify_one();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Prefetcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PrefetchPlan {
    Full,
    Preview,
    Skip,
}

fn prefetch_plan(path: &Path) -> PrefetchPlan {
    let Some((w, h)) = header_dimensions(path) else {
        return PrefetchPlan::Full;
    };
    let Some(bytes) = (w as u64)
        .checked_mul(h as u64)
        .and_then(|p| p.checked_mul(4))
    else {
        return PrefetchPlan::Skip;
    };
    if bytes > PREVIEW_SOURCE_MAX_BYTES {
        PrefetchPlan::Skip
    } else if bytes > MAX_CACHE_BYTES as u64 {
        PrefetchPlan::Preview
    } else {
        PrefetchPlan::Full
    }
}

fn into_preview(loaded: Loaded) -> Option<Preview> {
    let Loaded {
        image,
        format,
        has_alpha,
        anim,
    } = loaded;
    drop(anim);
    let dims = image.dimensions();
    let max_edge = dims.0.max(dims.1);
    let image = if max_edge <= PREVIEW_MAX_EDGE {
        image
    } else {
        let k = PREVIEW_MAX_EDGE as f32 / max_edge as f32;
        let w = ((dims.0 as f32 * k).round() as u32).max(1);
        let h = ((dims.1 as f32 * k).round() as u32).max(1);
        gpu::downsample_rgba(&image, w, h)
    };
    (image.as_raw().len() <= PREVIEW_MAX_BYTES).then_some(Preview {
        image,
        dims,
        format,
        has_alpha,
    })
}

fn header_dimensions(path: &Path) -> Option<(u32, u32)> {
    let file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut reader = BufReader::new(file);
    let mut signature = [0u8; 2];
    reader.read_exact(&mut signature).ok()?;
    if signature == [0xFF, 0xD8] {
        return jpeg_dimensions(&mut reader, len);
    }
    reader.seek(SeekFrom::Start(0)).ok()?;
    image::ImageReader::new(reader)
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

fn jpeg_dimensions<R: Read + Seek>(reader: &mut R, len: u64) -> Option<(u32, u32)> {
    loop {
        let mut byte = [0u8; 1];
        loop {
            reader.read_exact(&mut byte).ok()?;
            if byte[0] == 0xFF {
                break;
            }
        }
        let mut marker = 0xFF;
        while marker == 0xFF {
            reader.read_exact(&mut byte).ok()?;
            marker = byte[0];
        }
        match marker {
            0x00 | 0xD8 | 0xD9 | 0xDA => return None,
            0x01 | 0xD0..=0xD7 => continue,
            _ => {}
        }
        let mut segment_len = [0u8; 2];
        reader.read_exact(&mut segment_len).ok()?;
        let segment_len = u16::from_be_bytes(segment_len) as u64;
        if segment_len < 2 {
            return None;
        }
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) {
            if segment_len < 7 {
                return None;
            }
            let mut sof = [0u8; 5];
            reader.read_exact(&mut sof).ok()?;
            let height = u16::from_be_bytes([sof[1], sof[2]]) as u32;
            let width = u16::from_be_bytes([sof[3], sof[4]]) as u32;
            return (width > 0 && height > 0).then_some((width, height));
        }
        let skip = segment_len - 2;
        let pos = reader.stream_position().ok()?;
        if pos.checked_add(skip)? > len {
            return None;
        }
        reader.seek(SeekFrom::Current(skip as i64)).ok()?;
    }
}

fn loaded_bytes(loaded: &Loaded) -> usize {
    let base = loaded.image.as_raw().len();
    let anim = loaded.anim.as_ref().map_or(0, |a| a.memory_bytes());
    base + anim
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbaImage};
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn test_prefetch_cache_eviction_and_size() {
        let mut cache: HashMap<PathBuf, Cached> = HashMap::new();
        let make = || Loaded {
            image: RgbaImage::new(4, 4),
            format: Some(ImageFormat::Png),
            has_alpha: true,
            anim: None,
        };
        let p1 = PathBuf::from("a.png");
        let p2 = PathBuf::from("b.png");
        let p3 = PathBuf::from("c.png");
        cache.insert(p1.clone(), Cached::Full(make()));
        cache.insert(p2.clone(), Cached::Full(make()));

        let targets = [p2.clone(), p3];
        cache.retain(|k, _| targets.iter().any(|t| t == k));
        assert!(!cache.contains_key(&p1));
        assert!(cache.contains_key(&p2));
        assert!(loaded_bytes(&make()) < MAX_CACHE_BYTES);
    }

    #[test]
    fn test_prefetch_worker_and_epoch_filter() {
        let (tx, rx) = mpsc::channel();
        let mut pf = Prefetcher::with_sink(move |ep, path, cached| {
            let _ = tx.send((ep, path, cached));
        });
        let svg_path = PathBuf::from("assets/logo.svg");
        pf.request(vec![svg_path.clone()]);
        let (ep, path, cached) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(path, svg_path);
        assert!(matches!(*cached, Cached::Full(_)));

        pf.insert(ep.saturating_sub(1), PathBuf::from("stale.png"), *cached);
        assert!(pf.take(Path::new("stale.png")).is_none());

        let fresh = Cached::Full(Loaded {
            image: RgbaImage::new(2, 2),
            format: Some(ImageFormat::Png),
            has_alpha: false,
            anim: None,
        });
        pf.insert(ep, svg_path.clone(), fresh);
        assert!(matches!(pf.take(&svg_path), Some(Cached::Full(_))));
        pf.shutdown();
    }

    #[test]
    fn test_prefetch_previews_oversized_images() {
        let dir = std::env::temp_dir().join(format!("mithril_pf_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.png");
        let small = dir.join("small.png");
        RgbaImage::new(5000, 5000).save(&big).unwrap(); // ~100 MB RGBA, tiny on disk
        RgbaImage::new(16, 16).save(&small).unwrap();

        assert_eq!(prefetch_plan(&big), PrefetchPlan::Preview);
        assert_eq!(prefetch_plan(&small), PrefetchPlan::Full);

        let (tx, rx) = mpsc::channel();
        let mut pf = Prefetcher::with_sink(move |ep, path, cached| {
            let _ = tx.send((ep, path, cached));
        });
        pf.request(vec![big.clone(), small.clone()]);
        let (ep1, p1, c1) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (ep2, p2, c2) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(p1, big);
        assert_eq!(p2, small);
        match &*c1 {
            Cached::Preview(preview) => {
                assert_eq!(preview.dims, (5000, 5000));
                assert_eq!(preview.image.dimensions(), (2560, 2560));
                assert_eq!(preview.format, Some(ImageFormat::Png));
                assert!(preview.has_alpha);
                assert!(preview.image.as_raw().len() <= 32 * 1024 * 1024);
            }
            Cached::Full(_) => panic!("expected preview for oversized image"),
        }
        assert!(matches!(*c2, Cached::Full(_)));

        pf.insert(ep1, big.clone(), *c1);
        pf.insert(ep2, small.clone(), *c2);
        assert!(matches!(pf.take(&big), Some(Cached::Preview(_))));
        assert!(matches!(pf.take(&small), Some(Cached::Full(_))));
        pf.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_jpeg_dimensions_reads_header_only() {
        let dir = std::env::temp_dir().join(format!("mithril_pf_jpeg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fake-header.jpg");
        // SOI + APP0 segment (skipped) + SOF0 declaring 10000x20000 (800 MB RGBA).
        let bytes = [
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x06, 0x01, 0x02, 0x03,
            0x04, // APP0, length 6 (4 payload bytes)
            0xFF, 0xC0, 0x00, 0x11, 0x08, 0x4E, 0x20, 0x27, 0x10, // SOF0: h=20000, w=10000
        ];
        std::fs::write(&path, bytes).unwrap();

        assert_eq!(header_dimensions(&path), Some((10000, 20000)));
        assert_eq!(prefetch_plan(&path), PrefetchPlan::Preview);

        // 30000x20000 RGBA is 2.4 GB, above the background preview source cap.
        let huge = dir.join("huge-header.jpg");
        let huge_bytes = [
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x75, 0x30, 0x4E, 0x20,
        ];
        std::fs::write(&huge, huge_bytes).unwrap();
        assert_eq!(header_dimensions(&huge), Some((20000, 30000)));
        assert_eq!(prefetch_plan(&huge), PrefetchPlan::Skip);

        let real = dir.join("real.jpg");
        image::RgbImage::from_pixel(16, 8, image::Rgb([10, 20, 30]))
            .save(&real)
            .unwrap();
        assert_eq!(header_dimensions(&real), Some((16, 8)));
        assert_eq!(prefetch_plan(&real), PrefetchPlan::Full);

        let bad_sof = dir.join("bad-sof.jpg");
        std::fs::write(
            &bad_sof,
            [
                0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x04, 0x08, 0x00, 0x10, 0x00, 0x10,
            ],
        )
        .unwrap();
        assert_eq!(header_dimensions(&bad_sof), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
