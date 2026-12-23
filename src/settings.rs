use crate::media::{VideoEncoder, VideoProfile};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub video_profile: VideoProfile,
    pub video_encoder: VideoEncoder,
    /// Quality for both CPU (x264 CRF) and hardware encoders.
    pub crf: u8,
    /// Worker threads for the WebP folder copy. 0 = automatic (all cores, up to 16).
    pub workers: usize,
    pub window_size: Option<[f32; 2]>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            video_profile: VideoProfile::Crf,
            video_encoder: VideoEncoder::Cpu,
            crf: 31,
            workers: 0,
            window_size: None,
        }
    }
}

fn root() -> Option<PathBuf> {
    if cfg!(windows) {
        Some(std::env::var_os("LOCALAPPDATA")?.into())
    } else if cfg!(target_os = "macos") {
        Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))
    }
}

fn names() -> [&'static str; 3] {
    if cfg!(target_os = "linux") {
        [
            "easy-media-compress-rust",
            "easy-media-compress",
            "media-compress",
        ]
    } else {
        [
            "EasyMediaCompressRust",
            "EasyMediaCompress",
            "MediaCompress",
        ]
    }
}

impl Settings {
    pub fn load() -> Self {
        let Some(root) = root() else {
            return Self::default();
        };
        for dir in names() {
            let Ok(file) = fs::read(root.join(dir).join("settings.json")) else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(&file) else {
                continue;
            };
            if !value.is_object() {
                continue;
            }
            let video_profile = serde_json::from_value(value["video_profile"].clone())
                .unwrap_or_else(|_| {
                    if value["video_size_mode"].as_bool() == Some(true) {
                        VideoProfile::Size
                    } else {
                        VideoProfile::Crf
                    }
                });
            let video_encoder: VideoEncoder =
                serde_json::from_value(value["video_encoder"].clone()).unwrap_or_default();
            // The GUI exposes only CPU and GPU; normalize legacy vendor entries.
            let video_encoder = if video_encoder == VideoEncoder::Cpu {
                VideoEncoder::Cpu
            } else {
                VideoEncoder::Gpu
            };
            let crf = serde_json::from_value(value["crf"].clone()).unwrap_or(31);
            let workers = serde_json::from_value(value["workers"].clone()).unwrap_or(0);
            let window_size = serde_json::from_value(value["window_size"].clone())
                .ok()
                .or_else(|| {
                    let geometry = value["window_geometry"].as_str()?;
                    let size = geometry.split(['+', '-']).next()?;
                    let (w, h) = size.split_once('x')?;
                    Some([w.parse().ok()?, h.parse().ok()?])
                })
                .filter(|[w, h]: &[f32; 2]| {
                    (500.0..=5000.0).contains(w) && (250.0..=4000.0).contains(h)
                });
            return Self {
                video_profile,
                video_encoder,
                crf,
                workers,
                window_size,
            };
        }
        Self::default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        use std::io::Write;
        let Some(root) = root() else { return Ok(()) };
        let dir = root.join(names()[0]);
        fs::create_dir_all(&dir)?;
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.persist(dir.join("settings.json"))?;
        Ok(())
    }
}
