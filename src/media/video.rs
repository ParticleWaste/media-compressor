use super::{
    Cancellation, Cancelled, Details, Options, Tools, Update, VideoEncoder, VideoProfile,
};
use crate::process::{capture, command, run_process};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Stdio,
};

#[derive(Debug, Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    #[serde(default)]
    format: Container,
}

#[derive(Debug, Deserialize)]
struct Stream {
    width: u32,
    height: u32,
    #[serde(default)]
    codec_name: String,
    #[serde(default)]
    tags: Tags,
    #[serde(default)]
    side_data_list: Vec<SideData>,
}

#[derive(Debug, Default, Deserialize)]
struct Tags {
    rotate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SideData {
    rotation: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
struct Container {
    duration: Option<String>,
}

fn probe_video(exe: &Path, path: &Path, cancellation: &Cancellation) -> Result<(Stream, f64)> {
    let mut cmd = command(exe);
    cmd
        .args(["-v", "error", "-select_streams", "V:0", "-show_entries",
            "format=duration:stream=width,height,codec_name:stream_tags=rotate:stream_side_data=rotation", "-of", "json", "-i"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let (stdout, _) = run_process(&mut cmd, "ffprobe", cancellation, |stdout| {
        capture(stdout.expect("piped stdout"), 1024 * 1024)
    })?;
    let probe: Probe = serde_json::from_slice(&stdout).context("read video metadata")?;
    let mut stream = probe
        .streams
        .into_iter()
        .next()
        .context("No video stream found")?;
    let rotation = stream
        .tags
        .rotate
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| stream.side_data_list.iter().find_map(|data| data.rotation))
        .unwrap_or(0.0);
    if (rotation as i32).rem_euclid(180) != 0 {
        std::mem::swap(&mut stream.width, &mut stream.height);
    }
    ensure!(
        stream.width > 0 && stream.height > 0,
        "Invalid video dimensions"
    );
    let duration = probe
        .format
        .duration
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(0.0);
    Ok((stream, duration))
}

fn even(n: f64) -> u32 {
    (n as u32 / 2 * 2).max(2)
}

/// Hardware H.264 encoders, in priority order for the `Gpu` (auto) mode.
const HW_ENCODERS: &[&str] = &[
    "h264_nvenc",
    "h264_amf",
    "h264_qsv",
    "h264_videotoolbox",
    "h264_vaapi",
];

static AVAILABLE_ENCODERS: std::sync::OnceLock<Result<Vec<&'static str>, String>> =
    std::sync::OnceLock::new();

/// Query `ffmpeg -encoders` once per process for the hardware H.264 encoders
/// the bundled or system FFmpeg was built with.
fn hardware_h264_encoders(tools: &Tools) -> Result<&'static [&'static str]> {
    AVAILABLE_ENCODERS
        .get_or_init(|| {
            let exe = tools.ffmpeg().map_err(|error| format!("{error:#}"))?;
            let output = command(exe)
                .args(["-hide_banner", "-encoders"])
                .stdin(Stdio::null())
                .output()
                .map_err(|error| format!("query ffmpeg encoders: {error}"))?;
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            let encoders = HW_ENCODERS
                .iter()
                .copied()
                .filter(|name| {
                    text.lines()
                        .any(|line| line.split_whitespace().nth(1) == Some(*name))
                })
                .collect();
            Ok(encoders)
        })
        .as_deref()
        .map_err(|error| anyhow!("{error}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HwEncoder {
    Nvenc,
    Amf,
    Qsv,
    Videotoolbox,
    Vaapi,
}

impl HwEncoder {
    fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Amf => "h264_amf",
            Self::Qsv => "h264_qsv",
            Self::Videotoolbox => "h264_videotoolbox",
            Self::Vaapi => "h264_vaapi",
        }
    }

    /// Quality arguments that approximate libx264 CRF for the CRF profiles.
    ///
    /// Hardware encoders spend less effort per bit than x264 at `slow`, so an
    /// equal quality number would produce a much larger file (x264 CRF 30 can
    /// be several times smaller than NVENC `-cq 30`). Push the quality setting
    /// more aggressive to keep file sizes in the same ballpark. The exact ratio
    /// still depends on the content; raise `--crf` for smaller GPU files.
    fn codec_args(self, crf: u8) -> Vec<String> {
        let s = |value: &str| value.to_owned();
        // Map the user's CRF onto a comparable hardware quality level.
        let cq = |offset: u8| crf.saturating_add(offset).min(51);
        match self {
            // Constant quality: -cq with -b:v 0 switches NVENC to quality mode.
            // p5 improves bit efficiency over the p4 default.
            Self::Nvenc => vec![
                s("-preset"),
                s("p5"),
                s("-cq"),
                cq(8).to_string(),
                s("-b:v"),
                s("0"),
            ],
            Self::Amf => vec![
                s("-quality"),
                s("quality"),
                s("-rc"),
                s("cqp"),
                s("-qp_i"),
                cq(8).to_string(),
                s("-qp_p"),
                cq(8).to_string(),
            ],
            Self::Qsv => vec![
                s("-preset"),
                s("slow"),
                s("-global_quality"),
                cq(6).to_string(),
            ],
            // VideoToolbox quality is 0–100 with higher meaning better; crf 30
            // maps to q:v 42, roughly matching its aggressive compression.
            Self::Videotoolbox => vec![s("-q:v"), 72u8.saturating_sub(crf).to_string()],
            Self::Vaapi => vec![
                s("-rc_mode"),
                s("CQP"),
                s("-qp"),
                cq(6).to_string(),
            ],
        }
    }

    /// Extra arguments that switch the encoder to bitrate control for the 5 MB profile.
    fn bitrate_args(self) -> Vec<String> {
        let s = |value: &str| value.to_owned();
        match self {
            // AMF and VA-API default to constant quality; NVENC/QSV/VideoToolbox
            // fall back to VBR automatically when only -b:v is given.
            Self::Amf => vec![s("-rc"), s("vbr")],
            Self::Vaapi => vec![s("-rc_mode"), s("VBR")],
            _ => Vec::new(),
        }
    }
}

fn vaapi_device() -> Option<PathBuf> {
    if let Some(device) = std::env::var_os("MEDIA_COMPRESS_VAAPI_DEVICE").filter(|v| !v.is_empty())
    {
        return Some(PathBuf::from(device));
    }
    ["/dev/dri/renderD128", "/dev/dri/renderD129"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

fn encoder_index(name: &str) -> Option<HwEncoder> {
    match name {
        "h264_nvenc" => Some(HwEncoder::Nvenc),
        "h264_amf" => Some(HwEncoder::Amf),
        "h264_qsv" => Some(HwEncoder::Qsv),
        "h264_videotoolbox" => Some(HwEncoder::Videotoolbox),
        "h264_vaapi" => Some(HwEncoder::Vaapi),
        _ => None,
    }
}

fn pick(
    wanted: HwEncoder,
    available: &[&str],
    ready: impl Fn(HwEncoder) -> bool,
) -> Option<HwEncoder> {
    available.iter().find_map(|name| {
        let encoder = encoder_index(name)?;
        (encoder == wanted && ready(encoder)).then_some(encoder)
    })
}

/// Choose the hardware encoder for a video, or `None` to fall back to libx264.
/// `available` is already in the `HW_ENCODERS` priority order.
fn choose_encoder(options: &Options, available: &[&str]) -> Option<HwEncoder> {
    let vaapi_ready = vaapi_device().is_some();
    let ready = |encoder: HwEncoder| encoder != HwEncoder::Vaapi || vaapi_ready;
    match options.video_encoder {
        VideoEncoder::Cpu => None,
        VideoEncoder::Gpu => available.iter().find_map(|name| {
            let encoder = encoder_index(name)?;
            ready(encoder).then_some(encoder)
        }),
        VideoEncoder::Nvenc => pick(HwEncoder::Nvenc, available, ready),
        VideoEncoder::Amf => pick(HwEncoder::Amf, available, ready),
        VideoEncoder::Qsv => pick(HwEncoder::Qsv, available, ready),
        VideoEncoder::Videotoolbox => pick(HwEncoder::Videotoolbox, available, ready),
        VideoEncoder::Vaapi => pick(HwEncoder::Vaapi, available, ready),
    }
}

/// Arguments around the FFmpeg invocation, split into pre-input (`before`)
/// and post-input (`args`) parts.
struct Plan {
    before: Vec<String>,
    args: Vec<String>,
    encoder: Option<HwEncoder>,
}

fn video_args(
    tools: &Tools,
    stream: &Stream,
    duration: f64,
    options: &Options,
) -> Result<Plan> {
    let mut plan = Plan {
        before: Vec::new(),
        args: Vec::new(),
        encoder: None,
    };
    let profile = options.video_profile;
    if let Some(target) = profile.gif_target() {
        let filter = format!(
            r"fps=15,scale=if(lt(iw\,ih)\,{target}\,-2):if(lt(iw\,ih)\,-2\,{target}):flags=lanczos"
        );
        plan.args.extend(["-vf".into(), filter, "-loop".into(), "0".into()]);
        return Ok(plan);
    }

    let (w, h) = (stream.width, stream.height);
    let mut scaled = false;
    let mut filter: Option<String> = None;
    let budget = if profile == VideoProfile::Size {
        ensure!(
            duration > 0.0,
            "The 5 MB profile needs a known video duration"
        );
        let budget = 4.5 * 1024.0 * 1024.0 * 8.0 / duration - 64_000.0;
        ensure!(
            budget >= 1_000.0,
            "The video is too long for the 5 MB profile at 64 kb/s audio"
        );
        let mut scale = 1.0;
        while budget < f64::from(w) * f64::from(h) * scale * scale * 0.1 {
            scale *= 0.9;
        }
        filter = Some(format!(
            "scale={}:{}",
            even(f64::from(w) * scale),
            even(f64::from(h) * scale)
        ));
        scaled = true;
        budget
    } else {
        let target = match profile {
            VideoProfile::Crf480 => 480,
            VideoProfile::Crf720 => 720,
            _ => 0,
        };
        if target > 0 && w.min(h) > target {
            let scale = f64::from(target) / f64::from(w.min(h));
            filter = Some(format!(
                "scale={}:{}",
                even(f64::from(w) * scale),
                even(f64::from(h) * scale)
            ));
            scaled = true;
        }
        0.0
    };
    let needs_pad = !scaled && (w % 2 != 0 || h % 2 != 0);

    // VA-API operates on GPU surfaces, where there is no pad filter; fall back
    // to libx264 for the rare odd-dimension input instead of failing.
    let hw = if needs_pad {
        None
    } else if options.video_encoder == VideoEncoder::Cpu {
        None
    } else {
        choose_encoder(options, hardware_h264_encoders(tools)?)
    };
    plan.encoder = hw;

    if hw == Some(HwEncoder::Vaapi) {
        let device = vaapi_device().context("VA-API device")?;
        plan.before.extend([
            "-hwaccel".into(),
            "vaapi".into(),
            "-hwaccel_output_format".into(),
            "vaapi".into(),
            "-vaapi_device".into(),
            device.to_string_lossy().into_owned(),
        ]);
    }
    plan.args.extend([
        "-map".into(),
        "0:V:0".into(),
        "-map".into(),
        "0:a:0?".into(),
    ]);
    match hw {
        Some(HwEncoder::Vaapi) => {
            plan.args.extend(["-c:v".into(), "h264_vaapi".into()]);
        }
        Some(encoder) => {
            plan.args.extend([
                "-c:v".into(),
                encoder.name().into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
        }
        None => {
            plan.args.extend([
                "-c:v".into(),
                "libx264".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
        }
    }
    plan.args.extend(["-movflags".into(), "faststart".into()]);

    if let Some(f) = filter {
        let filter = if hw == Some(HwEncoder::Vaapi) {
            // scale_vaapi resizes on the GPU and writes nv12 surfaces.
            format!("scale_vaapi={}:format=nv12", f.trim_start_matches("scale="))
        } else {
            f
        };
        plan.args.extend(["-vf".into(), filter]);
    } else if needs_pad {
        plan.args.extend(["-vf".into(), "pad=ceil(iw/2)*2:ceil(ih/2)*2".into()]);
    }

    if profile == VideoProfile::Size {
        plan.args.extend(["-b:v".into(), (budget as u64).to_string()]);
        if let Some(encoder) = hw {
            plan.args.extend(encoder.bitrate_args());
        }
        plan.args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "64000".into(),
        ]);
    } else {
        match hw {
            Some(encoder) => plan.args.extend(encoder.codec_args(options.crf)),
            None => plan.args.extend([
                "-preset".into(),
                options.preset.clone(),
                "-crf".into(),
                options.crf.to_string(),
            ]),
        }
        plan.args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "128k".into(),
        ]);
    }
    Ok(plan)
}

fn run_ffmpeg(
    tools: &Tools,
    input: &Path,
    output: &Path,
    plan: &Plan,
    duration: f64,
    cancellation: &Cancellation,
    notify: &mut (impl FnMut(Update) + Send),
) -> Result<()> {
    let mut cmd = command(tools.ffmpeg()?);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args(&plan.before)
        .args(["-i"])
        .arg(input)
        .args(&plan.args)
        .args(["-stats_period", "0.2", "-progress", "pipe:1", "-nostats"])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    run_process(&mut cmd, "ffmpeg", cancellation, |stdout| {
        let stdout = stdout.expect("piped stdout");
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if duration > 0.0 {
                let seconds = line
                    .strip_prefix("out_time_us=")
                    .and_then(|value| value.parse::<f64>().ok());
                if let Some(micros) = seconds {
                    notify(Update::Progress(
                        (micros / 1_000_000.0 / duration).clamp(0.0, 0.99) as f32,
                    ));
                }
            }
        }
    })?;
    Ok(())
}

pub(super) fn encode(
    tools: &Tools,
    input: &Path,
    output: &Path,
    options: &Options,
    cancellation: &Cancellation,
    notify: &mut (impl FnMut(Update) + Send),
) -> Result<()> {
    let (stream, duration) = probe_video(tools.ffprobe()?, input, cancellation)?;
    let seconds = duration as u64;
    let time = if duration > 0.0 {
        if seconds >= 3600 {
            format!(
                "{}:{:02}:{:02}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            )
        } else {
            format!("{:02}:{:02}", seconds / 60, seconds % 60)
        }
    } else {
        String::new()
    };
    notify(Update::Details(Details {
        codec: stream.codec_name.clone(),
        duration: time,
        resolution: format!("{}×{}", stream.width, stream.height),
    }));

    let plan = video_args(tools, &stream, duration, options)?;
    match run_ffmpeg(tools, input, output, &plan, duration, cancellation, notify) {
        Ok(()) => Ok(()),
        // A hardware encoder can fail for reasons that CPU encoding handles
        // (missing runtime, unsupported option or frame size); retry once
        // with libx264 so the job still completes.
        Err(error) if plan.encoder.is_some() && !error.is::<Cancelled>() => {
            let mut cpu_options = options.clone();
            cpu_options.video_encoder = VideoEncoder::Cpu;
            let plan = video_args(tools, &stream, duration, &cpu_options)?;
            run_ffmpeg(tools, input, output, &plan, duration, cancellation, notify)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}
