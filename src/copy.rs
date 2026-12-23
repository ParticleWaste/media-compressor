use crate::media::{self, Cancellation, Cancelled, ImageFormat, ImageMode, Kind, Options, Tools};
use anyhow::{Context, Result};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
use walkdir::WalkDir;

/// A progress snapshot for a folder-to-WebP copy job: bytes done out of the
/// total plus the file currently being processed.
pub struct Progress {
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub current: PathBuf,
}

/// How many files ended up in the copy, including any that failed. Individual
/// failures are collected in `errors` so one bad photo does not stop the rest.
#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub files: usize,
    pub images: usize,
    pub copied: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

/// Find the next free "compressed" folder inside `root`: `compressed`, then
/// `compressed (2)`, `compressed (3)`, … skipping names that already exist.
pub fn next_output_folder(root: &Path) -> PathBuf {
    let base = root.join("compressed");
    if !base.exists() {
        return base;
    }
    (2..)
        .map(|n| root.join(format!("compressed ({n})")))
        .find(|path| !path.exists())
        .expect("a free 'compressed' folder name always exists")
}

/// Mirror `root` into `out_root`. Every image becomes a lossy WebP (quality 60,
/// same resolution and orientation); every other file is copied byte-for-byte
/// and folders keep their structure 1:1. `out_root` and any sibling folder
/// named `compressed*` are skipped so a previous copy is never mirrored again.
///
/// Files are converted by up to `workers` threads in parallel; a photo that
/// cannot be converted is copied as-is so the copy stays complete.
pub fn folder_to_webp(
    root: &Path,
    out_root: &Path,
    tools: &Tools,
    cancellation: &Cancellation,
    workers: usize,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<Summary> {
    let options = Options {
        image_format: ImageFormat::Webp,
        image_mode: ImageMode::Lossy,
        only: Some(Kind::Image),
        ..Options::default()
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new(); // (source, webp/copy target, original target)
    let mut used = HashSet::new();
    let mut total_bytes = 0u64;
    for entry in WalkDir::new(root).follow_root_links(true).sort_by_file_name() {
        cancellation.check()?;
        let entry = entry.with_context(|| format!("read {}", root.display()))?;
        let path = entry.path();
        let relative = match path.strip_prefix(root) {
            Ok(relative) => relative,
            Err(_) => continue,
        };
        // Never mirror the output copy itself or an earlier "compressed" copy.
        if path.starts_with(out_root) {
            continue;
        }
        if relative.components().count() == 1
            && let Some(name) = relative.file_name()
            && name.to_string_lossy().starts_with("compressed")
        {
            continue;
        }
        if entry.file_type().is_dir() {
            dirs.push(relative.to_path_buf());
        } else {
            let size = entry.metadata().map(|m| m.len()).unwrap_or_default();
            total_bytes = total_bytes.saturating_add(size);
            let original = out_root.join(relative);
            let mut target = original.clone();
            if media::kind(path) == Some(Kind::Image) {
                target = target.with_extension("webp");
            }
            target = unique_target(&target, &mut used);
            files.push((path.to_path_buf(), target, original));
        }
    }

    std::fs::create_dir_all(out_root).with_context(|| format!("create {}", out_root.display()))?;
    for dir in &dirs {
        let target = out_root.join(dir);
        std::fs::create_dir_all(&target).with_context(|| format!("create {}", target.display()))?;
    }

    let summary = Arc::new(Mutex::new(Summary::default()));
    let done_bytes = Arc::new(AtomicU64::new(0));
    let next = Arc::new(AtomicUsize::new(0));
    let workers = if workers == 0 {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        // Each worker encodes WebP multi-threaded now, so fewer workers keep
        // the machine busy without oversubscribing.
        (cores / 2).clamp(1, 16)
    } else {
        workers
    };
    let workers = workers.min(files.len()).max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let files = &files;
            let tools = tools;
            let options = &options;
            let cancellation = cancellation;
            let progress = progress;
            let summary = &summary;
            let done_bytes = &done_bytes;
            let next = &next;
            scope.spawn(move || {
                let mut local_errors: Vec<String> = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= files.len() {
                        break;
                    }
                    if cancellation.is_cancelled() {
                        break;
                    }
                    let (source, target, original) = &files[index];
                    if let Some(parent) = target.parent() {
                        // Idempotent across threads: directories were already mirrored.
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let is_image = media::kind(source) == Some(Kind::Image);
                    let result = if is_image {
                        media::convert(
                            tools,
                            source,
                            target,
                            Kind::Image,
                            options,
                            cancellation,
                            |_| {},
                        )
                        .map(|_| ())
                    } else {
                        std::fs::copy(source, target)
                            .map(|_| ())
                            .with_context(|| format!("copy {}", source.display()))
                    };
                    match result {
                        Ok(()) => {
                            let mut s = summary.lock().unwrap();
                            if is_image {
                                s.images += 1;
                            } else {
                                s.copied += 1;
                            }
                            s.files += 1;
                        }
                        Err(error) if error.is::<Cancelled>() => break,
                        Err(error) => {
                            let mut note = format!("{}: {error:#}", source.display());
                            // Keep the copy 1:1: an unconvertible photo is copied as-is.
                            if is_image && std::fs::copy(source, original).is_ok() {
                                note.push_str(" (kept original)");
                                let mut s = summary.lock().unwrap();
                                s.copied += 1;
                            }
                            local_errors.push(note);
                            let mut s = summary.lock().unwrap();
                            s.failed += 1;
                            s.files += 1;
                        }
                    }
                    let size = std::fs::metadata(source).map(|m| m.len()).unwrap_or_default();
                    let done = done_bytes.fetch_add(size, Ordering::Relaxed) + size;
                    progress(Progress {
                        done_bytes: done,
                        total_bytes,
                        current: source.clone(),
                    });
                }
                if !local_errors.is_empty() {
                    let mut s = summary.lock().unwrap();
                    for note in local_errors {
                        if s.errors.len() < 20 {
                            s.errors.push(note);
                        } else if s.errors.len() == 20 {
                            s.errors.push("… and more".into());
                            break;
                        }
                    }
                }
            });
        }
    });
    if cancellation.is_cancelled() {
        return Err(Cancelled.into());
    }
    Ok(summary.lock().unwrap().clone())
}

/// Resolve collisions between sources that map to the same target (for example
/// `photo.jpg` and `photo.webp` both becoming `photo.webp`) by appending a
/// serial, mirroring the queue's ` (N)` naming for duplicate outputs.
fn unique_target(target: &Path, used: &mut HashSet<PathBuf>) -> PathBuf {
    if used.insert(target.to_path_buf()) {
        return target.to_path_buf();
    }
    let stem = target.file_stem().unwrap_or_default().to_string_lossy();
    let ext = target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (1..)
        .map(|n| target.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|candidate| used.insert(candidate.clone()))
        .expect("a free target name always exists")
}
