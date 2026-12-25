use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
    sync::watch,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub mode: String,
    pub codec: String,
    pub container: String,
    pub audio: String,
    pub quality: String,
    pub resolution: i32,
    pub cpu: String,
    pub output: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hardware: bool,
    #[serde(rename = "hardwareMethod", skip_serializing_if = "Option::is_none")]
    pub hardware_method: Option<HardwareMethod>,
    #[serde(rename = "deleteSource", skip_serializing_if = "std::ops::Not::not")]
    pub delete_source: bool,
    #[serde(
        rename = "deleteSourceAfterRecovery",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub delete_source_after_recovery: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HardwareMethod {
    Vaapi,
    Qsv,
}

impl HardwareMethod {
    fn name(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::Qsv => "qsv",
        }
    }

    fn upload(self, format: &str) -> String {
        match self {
            Self::Vaapi => format!("format={format},hwupload"),
            Self::Qsv => format!("format={format},hwupload=extra_hw_frames=64"),
        }
    }

    fn encoder_args(self, codec: &str, quality: usize) -> Vec<String> {
        let quantizers = if codec == "hevc" {
            [32, 26, 21, 16]
        } else {
            [36, 26, 20, 14]
        };
        let mut args = vec!["-c:v".into(), format!("{codec}_{}", self.name())];
        match self {
            Self::Vaapi => args.extend(["-rc_mode", "CQP", "-global_quality"].map(str::to_owned)),
            Self::Qsv => args.push("-q:v".into()),
        }
        args.push(quantizers[quality].to_string());
        if codec == "vp9" {
            args.extend(["-low_power", "1"].map(str::to_owned));
        }
        args
    }
}

const QUALITIES: [&str; 4] = ["compact", "standard", "high", "near-lossless"];
const VIDEO_TAG: &str = "fnos_transcode";
const VIDEO_MARKER: &str = "video/v1";
const SOURCE_TAG: &str = "fnos_source";
const TS_PROVIDER: &str = "fnos-video-transcode/v1";
const INPUT_LIMITS: [&str; 4] = [
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,avi,mpeg,mpegts,mpegvideo,asf,flv,ogg,mp3,aac,flac,wav,aiff,ac3,eac3",
];

pub fn has_decode_error(log: &str) -> bool {
    // shortcut: FFmpeg reports decoder failures as text, revisit when upgrading the bundled build
    log.contains("corrupt decoded frame")
        || log.contains("Error processing packet in decoder: Invalid data found")
        || log.contains("Error while decoding stream")
        || log.contains("error while decoding")
}

pub fn has_mux_timestamp_error(log: &str) -> bool {
    log.contains("Non-monotonic DTS") && log.contains("Error submitting a packet to the muxer")
}

impl Settings {
    fn hardware_method(&self) -> Option<HardwareMethod> {
        self.hardware_method
            .or(self.hardware.then_some(HardwareMethod::Vaapi))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.delete_source || self.mode == "video",
            "仅视频转码支持删除原片"
        );
        ensure!(
            !self.delete_source_after_recovery || self.delete_source,
            "须先启用转码成功后删除原片"
        );
        ensure!(
            self.hardware_method().is_none()
                || (self.mode == "video" && matches!(self.codec.as_str(), "hevc" | "vp9")),
            "硬件编码仅支持 HEVC 和 VP9 视频"
        );
        ensure!(
            matches!(self.cpu.as_str(), "full" | "balanced" | "background"),
            "CPU 档位无效"
        );
        let convert_audio = matches!(self.audio.as_str(), "aac" | "opus" | "flac");
        if self.mode == "audio" && convert_audio {
            return Ok(());
        }
        ensure!(
            self.mode == "video"
                && matches!(self.codec.as_str(), "hevc" | "vp9" | "av1")
                && QUALITIES.contains(&self.quality.as_str()),
            "视频编码或画质无效"
        );
        ensure!(
            matches!(self.resolution, 0 | 480 | 720 | 1080 | 2160),
            "分辨率无效"
        );
        ensure!(
            (matches!(self.container.as_str(), "source" | "mkv")
                && (convert_audio || self.audio == "copy"))
                || (self.container == "mp4"
                    && self.codec != "vp9"
                    && matches!(self.audio.as_str(), "copy" | "aac")),
            "容器与所选编码不兼容"
        );
        Ok(())
    }

    pub fn format(&self) -> (&str, &str, &str) {
        if self.mode == "audio" {
            return match self.audio.as_str() {
                "aac" => ("ipod", "m4a", "aac"),
                "opus" => ("opus", "opus", "opus"),
                _ => ("flac", "flac", "flac"),
            };
        }
        let (muxer, ext) = match self.container.as_str() {
            "mp4" | "mov" | "webm" => (self.container.as_str(), self.container.as_str()),
            "ts" => ("mpegts", "ts"),
            _ => ("matroska", "mkv"),
        };
        (muxer, ext, &self.codec)
    }
}

#[derive(Default, Serialize)]
pub struct Engine {
    #[serde(skip)]
    ffmpeg: PathBuf,
    #[serde(skip)]
    ffprobe: PathBuf,
    #[serde(skip)]
    av1: String,
    #[serde(skip)]
    muxers: Vec<String>,
    #[serde(rename = "hardwareCodecs")]
    vaapi: HardwareDevice,
    #[serde(rename = "qsvCodecs")]
    qsv: HardwareDevice,
    pub ready: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Default, Serialize)]
#[serde(transparent)]
struct HardwareDevice {
    #[serde(skip)]
    device: PathBuf,
    #[serde(skip)]
    fnos_driver: bool,
    codecs: Vec<&'static str>,
}

impl HardwareDevice {
    fn command(&self, ffmpeg: &Path, args: &[String]) -> Command {
        let mut command = media_command(ffmpeg, args);
        if self.fnos_driver {
            command.envs([
                ("LD_LIBRARY_PATH", FNOS_MEDIA_LIB),
                ("LIBVA_DRIVERS_PATH", FNOS_VA_DRIVERS),
                ("LIBVA_DRIVER_NAME", "iHD"),
            ]);
        }
        command
    }

    fn device_args(&self, method: HardwareMethod) -> Vec<String> {
        match method {
            HardwareMethod::Vaapi => vec![
                "-vaapi_device".into(),
                self.device.to_string_lossy().into_owned(),
            ],
            HardwareMethod::Qsv => vec![
                "-init_hw_device".into(),
                format!("vaapi=va:{}", self.device.display()),
                "-init_hw_device".into(),
                "qsv=qs@va".into(),
                "-filter_hw_device".into(),
                "qs".into(),
            ],
        }
    }
}

const FNOS_MEDIA_LIB: &str = "/usr/trim/lib/mediasrv/lib";
const FNOS_VA_DRIVERS: &str = "/usr/trim/lib/mediasrv/lib/dri";

pub async fn inspect_dir(dir: &Path) -> Engine {
    inspect(
        dir.join("ffmpeg"),
        &[dir.join("ffprobe")],
        Instant::now() + Duration::from_secs(10),
    )
    .await
}

fn trusted(path: PathBuf) -> Option<PathBuf> {
    let real = path.canonicalize().ok()?;
    let meta = fs::metadata(&real).ok()?;
    if !meta.is_file() || meta.mode() & 0o111 == 0 {
        return None;
    }
    root_owned(&real).then_some(real)
}

fn root_owned(path: &Path) -> bool {
    path.ancestors().all(|path| {
        fs::metadata(path).is_ok_and(|meta| meta.uid() == 0 && meta.mode() & 0o022 == 0)
    })
}

async fn probe_hardware(ffmpeg: &Path, method: HardwareMethod) -> HardwareDevice {
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return HardwareDevice::default();
    };
    let mut nodes = entries
        .flatten()
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b"renderD"))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    nodes.sort_unstable();
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut best = HardwareDevice::default();
    for node in nodes {
        let device = Path::new("/dev/dri").join(node.file_name().unwrap_or_default());
        if !device.exists() {
            continue;
        }
        let intel = fs::read_to_string(node.join("device/vendor"))
            .is_ok_and(|vendor| vendor.trim() == "0x8086");
        if method == HardwareMethod::Qsv && !intel {
            continue;
        }
        let fnos_driver = intel
            && [FNOS_MEDIA_LIB, FNOS_VA_DRIVERS].iter().all(|dir| {
                root_owned(Path::new(dir))
                    && fs::canonicalize(dir).is_ok_and(|path| path.is_dir() && root_owned(&path))
            });
        let mut hardware = HardwareDevice {
            device,
            fnos_driver,
            codecs: Vec::new(),
        };
        for codec in ["hevc", "vp9"] {
            let mut args = hardware.device_args(method);
            args.extend(
                [
                    "-hide_banner",
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-xerror",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x240:rate=30",
                    "-frames:v",
                    "8",
                    "-vf",
                    &method.upload("nv12"),
                ]
                .map(str::to_owned),
            );
            args.extend(method.encoder_args(codec, 1));
            args.extend(["-f".into(), "null".into(), "-".into()]);
            match run(
                hardware.command(ffmpeg, &args),
                "balanced",
                &[],
                &cancel,
                Some(deadline),
                None,
            )
            .await
            {
                Ok(_) => hardware.codecs.push(codec),
                Err(err) if method == HardwareMethod::Qsv => {
                    eprintln!(
                        "{}: {} 的 QSV {} 探测失败：{err:#}",
                        ffmpeg.display(),
                        hardware.device.display(),
                        codec.to_uppercase()
                    );
                }
                Err(_) => {}
            }
        }
        if hardware.codecs.len() == 2 {
            return hardware;
        }
        if hardware.codecs.len() > best.codecs.len() {
            best = hardware;
        }
    }
    best
}

pub async fn system_engine(bundled: Option<&Engine>) -> Engine {
    let dirs = [
        "/usr/local/bin",
        "/usr/bin",
        "/usr/trim/bin",
        "/usr/trim/lib/mediasrv/bin",
    ];
    let mut probes: Vec<_> = dirs
        .iter()
        .filter_map(|dir| trusted(Path::new(dir).join("ffprobe")))
        .collect();
    if let Some(engine) = bundled.filter(|engine| !engine.ffprobe.as_os_str().is_empty()) {
        probes.push(engine.ffprobe.clone());
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut first = None;
    let mut tried = Vec::new();
    for ffmpeg in dirs
        .iter()
        .filter_map(|dir| trusted(Path::new(dir).join("ffmpeg")))
    {
        if tried.contains(&ffmpeg) {
            continue;
        }
        tried.push(ffmpeg.clone());
        let engine = inspect(ffmpeg, &probes, deadline).await;
        if engine.ready {
            return engine;
        }
        first.get_or_insert(engine);
    }
    first.unwrap_or_else(|| Engine {
        error: "在系统目录中找不到可信的 FFmpeg 可执行文件".into(),
        ..Engine::default()
    })
}

async fn inspect(ffmpeg: PathBuf, probes: &[PathBuf], deadline: Instant) -> Engine {
    let mut e = Engine {
        ffmpeg,
        ..Engine::default()
    };
    let cancel = CancellationToken::new();
    let ffmpeg = &e.ffmpeg;
    let token = &cancel;
    let output = |args: Vec<String>| async move {
        run(
            media_command(ffmpeg, &args),
            "balanced",
            &[],
            token,
            Some(deadline),
            None,
        )
        .await
    };
    let result: Result<()> = async {
        let version = output(vec!["-version".into()])
            .await
            .with_context(|| format!("无法运行 {}", e.ffmpeg.display()))?;
        e.version = String::from_utf8_lossy(&version)
            .lines()
            .next()
            .unwrap_or_default()
            .into();
        for (flag, required) in [
            (
                "-encoders",
                ["libx265", "libvpx-vp9", "aac", "libopus", "flac"],
            ),
            ("-muxers", ["matroska", "mp4", "ipod", "opus", "flac"]),
        ] {
            let result = output(vec!["-hide_banner".into(), flag.into()])
                .await
                .with_context(|| format!("无法检查 FFmpeg 的 {flag}"))?;
            let text = String::from_utf8_lossy(&result);
            let fields: Vec<_> = text.split_whitespace().collect();
            for name in required {
                ensure!(fields.contains(&name), "FFmpeg 缺少 {name}");
            }
            if flag == "-encoders" {
                e.av1 = ["libaom-av1", "libsvtav1"]
                    .into_iter()
                    .find(|name| fields.contains(name))
                    .context("FFmpeg 缺少 AV1 编码器（libaom-av1 或 libsvtav1）")?
                    .into();
            } else {
                e.muxers = fields.into_iter().map(str::to_owned).collect();
            }
        }
        let mut last = "已找到 FFmpeg，但系统目录中没有可信的 FFprobe".to_owned();
        for path in probes {
            match run(
                media_command(path, &["-version".into()]),
                "balanced",
                &[],
                &cancel,
                Some(deadline),
                None,
            )
            .await
            {
                Ok(_) => {
                    e.ffprobe = path.clone();
                    return Ok(());
                }
                Err(err) => last = format!("已找到 FFmpeg，但无法运行 {}：{err}", path.display()),
            }
        }
        bail!("{last}");
    }
    .await;
    match result {
        Ok(()) => {
            e.ready = true;
            (e.vaapi, e.qsv) = tokio::join!(
                probe_hardware(&e.ffmpeg, HardwareMethod::Vaapi),
                probe_hardware(&e.ffmpeg, HardwareMethod::Qsv)
            );
        }
        Err(err) => e.error = format!("{err:#}"),
    }
    e
}

fn affinity() -> io::Result<libc::cpu_set_t> {
    let mut set = unsafe { std::mem::zeroed() };
    if unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(set)
}

pub fn cpu_count() -> usize {
    affinity()
        .map(|set| unsafe { libc::CPU_COUNT(&set) as usize })
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

fn cpu_limit(mode: &str, count: usize) -> (usize, u64) {
    match mode {
        "background" => (1, 25),
        "balanced" if count == 1 => (1, 50),
        "balanced" => (count / 2, 100),
        _ => (count, 100),
    }
}

fn child_setup(mode: &str, files: &[File], parent: libc::pid_t) -> io::Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::getppid() } != parent {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    let allowed = affinity()?;
    let available = unsafe { libc::CPU_COUNT(&allowed) } as usize;
    let (cores, _) = cpu_limit(mode, available);
    if cores < available {
        let mut subset = unsafe { std::mem::zeroed() };
        let mut remaining = cores;
        for id in 0..libc::CPU_SETSIZE as usize {
            if unsafe { libc::CPU_ISSET(id, &allowed) } {
                unsafe { libc::CPU_SET(id, &mut subset) };
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
        if unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &subset) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    let nice = match mode {
        "background" => {
            if unsafe { libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13) } == -1 {
                return Err(io::Error::last_os_error());
            }
            19
        }
        "balanced" => 5,
        _ => 0,
    };
    if nice > 0
        && unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) } < nice
        && unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    for (index, file) in files.iter().enumerate() {
        if unsafe { libc::dup2(file.as_raw_fd(), 3 + index as i32) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub struct EncodeProgress {
    pub percent: f64,
    pub speed: f64,
    pub eta_seconds: Option<u64>,
    pub written_bytes: Option<u64>,
}

type Progress<'a> = Option<(f64, &'a (dyn Fn(EncodeProgress) + Sync))>;

pub struct EncodeControl<'a> {
    pub cancel: &'a CancellationToken,
    pub pause: watch::Receiver<bool>,
    pub paused: &'a (dyn Fn(bool) + Sync),
    pub update: &'a (dyn Fn(EncodeProgress) + Sync),
}

fn media_command(binary: &Path, args: &[String]) -> Command {
    let mut command = Command::new(binary);
    command.args(args).env_clear().envs([
        ("PATH", "/usr/bin:/bin"),
        ("LC_ALL", "C"),
        ("OPENBLAS_NUM_THREADS", "1"),
    ]);
    command
}

async fn run(
    command: Command,
    mode: &str,
    files: &[&File],
    cancel: &CancellationToken,
    deadline: Option<Instant>,
    encoding: Option<(f64, EncodeControl<'_>)>,
) -> Result<Vec<u8>> {
    let (stdout, _) = run_with_stderr(command, mode, files, cancel, deadline, encoding).await?;
    Ok(stdout)
}

async fn run_with_stderr(
    mut command: Command,
    mode: &str,
    files: &[&File],
    cancel: &CancellationToken,
    deadline: Option<Instant>,
    mut encoding: Option<(f64, EncodeControl<'_>)>,
) -> Result<(Vec<u8>, String)> {
    ensure!(!cancel.is_cancelled(), "任务已取消");
    ensure!(deadline.is_none_or(|end| Instant::now() < end), "运行超时");
    let inherited = files
        .iter()
        .map(|file| {
            let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) };
            if fd == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let parent = unsafe { libc::getpid() };
    let child_mode = mode.to_owned();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    // The child uses only syscalls before exec and duplicates descriptors above the reserved targets.
    unsafe { command.pre_exec(move || child_setup(&child_mode, &inherited, parent)) };
    let mut child = command.spawn()?;
    drop(command);
    let group = -(child.id().context("无法读取转码进程 ID")? as libc::pid_t);
    let stdout = child.stdout.take().context("无法打开转码进程输出")?;
    let stderr = child.stderr.take().context("无法打开转码进程错误输出")?;
    let (_, duty) = cpu_limit(mode, cpu_count());
    let progress = encoding
        .as_ref()
        .map(|(duration, control)| (*duration, control.update));
    let (pause_applied, mut pause_snapshot) = watch::channel(false);
    let status = async {
        let result = async {
            let mut next = Instant::now() + Duration::from_millis(duty);
            let mut throttled = false;
            if let Some((_, control)) = &mut encoding {
                control.pause.mark_changed();
            }
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        unsafe { libc::kill(group, libc::SIGKILL) };
                        child.wait().await?;
                        bail!("任务已取消");
                    }
                    _ = async { match deadline { Some(end) => sleep_until(end).await, None => std::future::pending().await } } => {
                        unsafe { libc::kill(group, libc::SIGKILL) };
                        child.wait().await?;
                        bail!("运行超时");
                    }
                    status = child.wait() => return Ok(status?),
                    change = async {
                        match &mut encoding {
                            Some((_, control)) => control.pause.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        change.context("暂停控制已关闭")?;
                        let (_, control) = encoding.as_mut().unwrap();
                        let paused = *control.pause.borrow_and_update();
                        if paused != *pause_applied.borrow() {
                            let signal = if paused { libc::SIGSTOP } else { libc::SIGCONT };
                            if unsafe { libc::kill(group, signal) } == -1 {
                                let error = io::Error::last_os_error();
                                if error.raw_os_error() == Some(libc::ESRCH) {
                                    return Ok(child.wait().await?);
                                }
                                return Err(error).context("切换转码进程暂停状态失败");
                            }
                            pause_applied.send_replace(paused);
                            (control.paused)(paused);
                            throttled = false;
                            next = Instant::now() + Duration::from_millis(duty);
                        }
                    }
                    _ = sleep_until(next), if duty < 100 && !*pause_applied.borrow() => {
                        throttled = !throttled;
                        let (signal, delay) = if throttled { (libc::SIGSTOP, 100 - duty) } else { (libc::SIGCONT, duty) };
                        unsafe { libc::kill(group, signal) };
                        next = Instant::now() + Duration::from_millis(delay);
                    }
                }
            }
        }.await;
        if result.is_err() {
            // Close both pipes before joining their readers when process control fails.
            if child.id().is_some() {
                unsafe { libc::kill(group, libc::SIGKILL) };
                let _ = child.wait().await;
            }
        }
        result
    };
    let (status, stdout, stderr) = tokio::join!(
        status,
        read_stdout(stdout, progress, &mut pause_snapshot),
        read_tail(stderr)
    );
    let status = status?;
    let stderr = stderr?;
    if !status.success() {
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!("{status}");
        }
        bail!("{status}\n{detail}");
    }
    Ok((stdout?, stderr))
}

async fn read_stdout(
    mut stdout: impl AsyncRead + Unpin,
    progress: Progress<'_>,
    pause: &mut watch::Receiver<bool>,
) -> Result<Vec<u8>> {
    if let Some((duration, update)) = progress {
        let mut lines = BufReader::new(stdout).lines();
        let mut tail = VecDeque::with_capacity(64);
        let mut first = None;
        let mut last = None;
        let mut samples = 0;
        let mut speed = 0.0;
        let mut position = None;
        let mut report = EncodeProgress::default();
        let has_duration = duration.is_finite() && duration > 0.0;
        while let Some(line) = lines.next_line().await? {
            if tail.len() == 64 {
                tail.pop_front();
            }
            tail.push_back(line);
            let line = tail.back().unwrap();
            match line.split_once('=') {
                Some(("total_size", value)) => {
                    if let Ok(bytes) = value.parse() {
                        report.written_bytes = Some(bytes);
                    }
                    continue;
                }
                Some(("out_time_us", value)) => {
                    position = value.parse::<i64>().ok().map(|micros| micros as f64 / 1e6);
                    continue;
                }
                Some(("progress", "continue" | "end")) => {}
                _ => continue,
            }
            let changed = pause.has_changed().unwrap_or_default();
            if *pause.borrow_and_update() {
                position = None;
                continue;
            }
            if changed {
                first = None;
                last = None;
                samples = 0;
                speed = 0.0;
                report.speed = 0.0;
                report.eta_seconds = None;
            }
            let now = Instant::now();
            if let Some(position) = position.take().filter(|&position| position > 0.0)
                && last.is_none_or(|(then, previous)| {
                    position > previous && now.duration_since(then) >= Duration::from_millis(100)
                })
            {
                let started = *first.get_or_insert(now);
                if let Some((then, previous)) = last {
                    let rate = (position - previous) / now.duration_since(then).as_secs_f64();
                    speed = if samples == 0 {
                        rate
                    } else {
                        0.75 * speed + 0.25 * rate
                    };
                    samples += 1;
                }
                last = Some((now, position));
                report.speed =
                    if samples >= 3 && now.duration_since(started) >= Duration::from_secs(3) {
                        speed
                    } else {
                        0.0
                    };
                if has_duration {
                    report.percent = (position / duration * 100.0).min(99.9);
                    report.eta_seconds = (report.speed > 0.0 && position < duration)
                        .then(|| ((duration - position) / report.speed).ceil() as u64);
                }
            }
            update(report);
        }
        let mut body = Vec::new();
        for line in tail {
            body.extend_from_slice(line.as_bytes());
            body.push(b'\n');
        }
        return Ok(body);
    }
    let mut body = Vec::new();
    (&mut stdout)
        .take((4 << 20) + 1)
        .read_to_end(&mut body)
        .await?;
    let oversized = body.len() > 4 << 20;
    if oversized {
        tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await?;
        bail!("媒体信息超出大小限制");
    }
    Ok(body)
}

async fn read_tail(mut stderr: impl AsyncRead + Unpin) -> Result<String> {
    let mut tail = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let len = stderr.read(&mut chunk).await?;
        if len == 0 {
            break;
        }
        tail.extend_from_slice(&chunk[..len]);
        tail.drain(..tail.len().saturating_sub(4096));
    }
    Ok(String::from_utf8_lossy(&tail).into_owned())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Stream {
    index: u32,
    codec_type: String,
    codec_name: String,
    pix_fmt: String,
    disposition: Disposition,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Disposition {
    default: u32,
    attached_pic: u32,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Format {
    duration: String,
    format_name: String,
    tags: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Program {
    tags: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct MediaInfo {
    streams: Vec<Stream>,
    format: Format,
    programs: Vec<Program>,
    chapters: Vec<serde::de::IgnoredAny>,
}

impl MediaInfo {
    fn video(&self) -> Option<&Stream> {
        self.streams
            .iter()
            .find(|stream| stream.codec_type == "video" && stream.disposition.attached_pic == 0)
    }

    pub fn has_unmapped_content(&self) -> bool {
        let primary_video = self.video().map(|stream| stream.index);
        !self.chapters.is_empty()
            || self
                .streams
                .iter()
                .any(|stream| stream.codec_type != "audio" && Some(stream.index) != primary_video)
    }

    pub fn source_id(&self) -> Option<&str> {
        if self.format.format_name == "mpegts" {
            return self.programs.iter().find_map(|program| {
                program
                    .tags
                    .get("service_name")?
                    .strip_prefix("fnos-source:")
            });
        }
        self.format.tags.iter().find_map(|(key, value)| {
            key.eq_ignore_ascii_case(SOURCE_TAG)
                .then_some(value.as_str())
        })
    }

    pub fn matches_video(&self, codec: &str, source: &Self) -> bool {
        self.already_transcoded()
            && self.video().is_some_and(|video| video.codec_name == codec)
            && match (
                self.format.duration.parse::<f64>(),
                source.format.duration.parse::<f64>(),
            ) {
                (Ok(output), Ok(input)) => output > 0.0 && (output - input).abs() <= 0.5,
                _ => true,
            }
    }

    pub fn already_transcoded(&self) -> bool {
        self.video().is_some()
            && if self.format.format_name == "mpegts" {
                self.programs.iter().any(|program| {
                    program
                        .tags
                        .get("service_provider")
                        .is_some_and(|value| value == TS_PROVIDER)
                })
            } else {
                self.format
                    .format_name
                    .split(',')
                    .any(|name| matches!(name, "matroska" | "webm" | "mp4" | "mov"))
                    && self.format.tags.iter().any(|(key, value)| {
                        key.eq_ignore_ascii_case(VIDEO_TAG) && value == VIDEO_MARKER
                    })
            }
    }
}

impl Engine {
    pub fn check_hardware(&self, s: &Settings) -> Result<()> {
        self.hardware_device(s).map(|_| ())
    }

    fn hardware_device(&self, s: &Settings) -> Result<Option<(HardwareMethod, &HardwareDevice)>> {
        let Some(method) = s.hardware_method() else {
            return Ok(None);
        };
        let device = match method {
            HardwareMethod::Vaapi => &self.vaapi,
            HardwareMethod::Qsv => &self.qsv,
        };
        ensure!(
            device.codecs.contains(&s.codec.as_str()),
            "当前转码引擎未通过 {} 的 {} 编码检测，请选择其他编码方式",
            method.name().to_uppercase(),
            s.codec.to_uppercase()
        );
        Ok(Some((method, device)))
    }

    pub async fn probe(
        &self,
        mode: &str,
        input: &File,
        cancel: &CancellationToken,
    ) -> Result<MediaInfo> {
        self.probe_until(mode, input, cancel, Duration::from_secs(60))
            .await
    }

    pub async fn probe_until(
        &self,
        mode: &str,
        input: &File,
        cancel: &CancellationToken,
        limit: Duration,
    ) -> Result<MediaInfo> {
        let args = ["-v", "error"].into_iter().chain(INPUT_LIMITS).chain([
            "-show_entries", "format=duration,format_name:format_tags=fnos_transcode,fnos_source:program_tags=service_provider,service_name:stream=index,codec_type,codec_name,pix_fmt:stream_disposition=default,attached_pic:chapter=id",
            "-of", "json", "-i", "/proc/self/fd/3",
        ]).map(str::to_owned).collect::<Vec<_>>();
        let data = run(
            media_command(&self.ffprobe, &args),
            mode,
            &[input],
            cancel,
            Some(Instant::now() + limit),
            None,
        )
        .await
        .context("读取媒体信息失败")?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub async fn verify_video(
        &self,
        mode: &str,
        input: &File,
        info: &MediaInfo,
        cancel: &CancellationToken,
        update: Option<&(dyn Fn(EncodeProgress) + Sync)>,
    ) -> Result<()> {
        let cores = cpu_limit(mode, cpu_count()).0.to_string();
        let stats_period = if update.is_some() { "1" } else { "3600" };
        let args = [
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-xerror",
            "-threads",
            &cores,
            "-progress",
            "pipe:1",
            "-stats_period",
            stats_period,
            "-nostats",
        ]
        .into_iter()
        .chain(INPUT_LIMITS)
        .chain([
            "-i",
            "/proc/self/fd/3",
            "-map",
            "0:V:0",
            "-map",
            "0:a?",
            "-f",
            "null",
            "-",
        ])
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let (progress, stderr) = if let Some(update) = update {
            let (_pause_tx, pause) = watch::channel(false);
            let paused = |_paused: bool| {};
            let report = |value: EncodeProgress| update(value);
            let control = EncodeControl {
                cancel,
                pause,
                paused: &paused,
                update: &report,
            };
            let duration = info.format.duration.parse::<f64>().unwrap_or(f64::NAN);
            run_with_stderr(
                media_command(&self.ffmpeg, &args),
                mode,
                &[input],
                cancel,
                None,
                Some((duration, control)),
            )
            .await?
        } else {
            run_with_stderr(
                media_command(&self.ffmpeg, &args),
                mode,
                &[input],
                cancel,
                None,
                None,
            )
            .await?
        };
        ensure!(!has_decode_error(&stderr), "成品存在解码错误");
        let progress = String::from_utf8_lossy(&progress);
        ensure!(
            progress.lines().last() == Some("progress=end")
                && progress
                    .lines()
                    .rev()
                    .find_map(|line| line.strip_prefix("frame="))
                    .and_then(|frames| frames.trim().parse::<u64>().ok())
                    .is_some_and(|frames| frames > 0),
            "成品没有可用的视频帧"
        );
        if let Ok(duration) = info.format.duration.parse::<f64>()
            && duration.is_finite()
            && duration > 0.5
        {
            ensure!(
                progress
                    .lines()
                    .rev()
                    .find_map(|line| line.strip_prefix("out_time_us="))
                    .and_then(|time| time.parse::<i64>().ok())
                    .is_some_and(|time| time as f64 / 1e6 >= duration - 0.5),
                "成品提前结束"
            );
        }
        Ok(())
    }

    pub async fn thumbnail(&self, input: &File) -> Result<Vec<u8>> {
        let args = [
            "-v",
            "error",
            "-nostdin",
            "-filter_threads",
            "1",
            "-threads",
            "1",
            "-max_pixels",
            "33554432",
        ]
        .into_iter()
        .chain(INPUT_LIMITS)
        .chain([
            "-i",
            "/proc/self/fd/3",
            "-map",
            "0:V:0",
            "-frames:v",
            "1",
            "-vf",
            "scale=192:108:force_original_aspect_ratio=decrease:force_divisible_by=2",
            "-c:v",
            "mjpeg",
            "-threads:v",
            "1",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .map(str::to_owned)
        .collect::<Vec<_>>();
        run(
            media_command(&self.ffmpeg, &args),
            "background",
            &[input],
            &CancellationToken::new(),
            Some(Instant::now() + Duration::from_secs(8)),
            None,
        )
        .await
    }

    pub fn output_settings(&self, mut s: Settings, path: &str, info: &MediaInfo) -> Settings {
        if s.mode != "video" || s.container != "source" {
            return s;
        }
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let supports = |muxer: &str, audio: &[&str]| {
            self.muxers.iter().any(|m| m == muxer)
                && info.format.format_name.split(',').any(|m| m == muxer)
                && if s.audio == "copy" {
                    info.streams
                        .iter()
                        .filter(|stream| stream.codec_type == "audio")
                        .all(|stream| audio.contains(&stream.codec_name.as_str()))
                } else {
                    audio.contains(&s.audio.as_str())
                }
        };
        s.container = match ext.as_str() {
            "mp4" | "m4v" if supports("mp4", &["aac", "alac", "mp3", "ac3", "eac3", "opus"]) => {
                "mp4"
            }
            "mov"
                if s.codec == "hevc"
                    && supports(
                        "mov",
                        &[
                            "aac",
                            "alac",
                            "mp3",
                            "pcm_s16le",
                            "pcm_s16be",
                            "pcm_s24le",
                            "pcm_s24be",
                        ],
                    ) =>
            {
                "mov"
            }
            "webm" if s.codec != "hevc" && supports("webm", &["opus", "vorbis"]) => "webm",
            "ts" if s.codec == "hevc"
                && supports("mpegts", &["aac", "ac3", "eac3", "mp2", "mp3"]) =>
            {
                "ts"
            }
            _ => "mkv",
        }
        .into();
        s
    }

    pub async fn encode(
        &self,
        s: &Settings,
        info: &MediaInfo,
        input: &File,
        output: &File,
        source_id: &str,
        control: EncodeControl<'_>,
    ) -> Result<bool> {
        let hardware = self.hardware_device(s)?;
        let (cores, _) = cpu_limit(&s.cpu, cpu_count());
        let cores = cores.to_string();
        let mut args = [
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-y",
            "-progress",
            "pipe:1",
            "-nostats",
            "-filter_threads",
            &cores,
            "-threads",
            &cores,
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(
            hardware
                .map(|(method, device)| device.device_args(method))
                .into_iter()
                .flatten(),
        )
        .chain(INPUT_LIMITS.into_iter().map(str::to_owned))
        .chain(["-i".into(), "/proc/self/fd/3".into()])
        .collect::<Vec<_>>();
        if s.delete_source {
            args.insert(0, "-xerror".into());
        }
        let mut push = |items: &[&str]| args.extend(items.iter().map(|s| (*s).to_owned()));
        if s.mode == "audio" {
            let audio = info
                .streams
                .iter()
                .filter(|stream| stream.codec_type == "audio")
                .rev()
                .max_by_key(|stream| stream.disposition.default == 1)
                .context("输入没有可转换的音轨")?;
            push(&["-map", &format!("0:{}", audio.index)]);
        } else {
            let video = info.video().context("输入没有可转换的视频轨")?;
            push(&[
                "-map",
                &format!("0:{}", video.index),
                "-map",
                "0:a?",
                "-threads:v",
                &cores,
            ]);
            let quality = QUALITIES
                .iter()
                .position(|q| *q == s.quality)
                .context("画质无效")?;
            let mut filters = Vec::new();
            if s.resolution != 0 {
                let size = s.resolution;
                filters.push(format!(
                    "scale=w='min(iw,trunc({size}*16/9/2)*2)':h='min(ih,{size})':force_original_aspect_ratio=decrease:force_divisible_by=2"
                ));
            }
            if let Some((method, _)) = hardware {
                let pixel_format = match video.pix_fmt.as_str() {
                    "yuv420p" | "nv12" => "nv12",
                    "yuv420p10le" | "p010le" => "p010le",
                    _ => bail!(
                        "硬件编码支持 8 位和 10 位 4:2:0 视频，当前像素格式为 {}，请使用软件编码",
                        video.pix_fmt
                    ),
                };
                let encoder_args = method.encoder_args(&s.codec, quality);
                push(&encoder_args.iter().map(String::as_str).collect::<Vec<_>>());
                if method == HardwareMethod::Qsv && pixel_format == "p010le" {
                    push(&[
                        "-profile:v",
                        if s.codec == "hevc" {
                            "main10"
                        } else {
                            "profile2"
                        },
                    ]);
                }
                filters.push(method.upload(pixel_format));
            } else {
                let (encoder, crfs) = match s.codec.as_str() {
                    "hevc" => ("libx265", [32, 27, 22, 15]),
                    "vp9" => ("libvpx-vp9", [37, 31, 24, 16]),
                    "av1" => (self.av1.as_str(), [39, 32, 25, 16]),
                    _ => bail!("视频编码无效"),
                };
                push(&["-c:v", encoder, "-crf", &crfs[quality].to_string()]);
                match s.codec.as_str() {
                    "hevc" => {
                        push(&[
                            "-preset",
                            "medium",
                            "-x265-params",
                            &format!("log-level=error:pools={cores}"),
                        ]);
                    }
                    "vp9" => push(&[
                        "-b:v",
                        "0",
                        "-deadline",
                        "good",
                        "-cpu-used",
                        "3",
                        "-row-mt",
                        "1",
                    ]),
                    _ if encoder == "libsvtav1" => push(&["-b:v", "0", "-preset", "8"]),
                    _ => push(&["-b:v", "0", "-cpu-used", "6", "-row-mt", "1"]),
                }
            }
            if s.codec == "hevc" && matches!(s.container.as_str(), "mp4" | "mov") {
                push(&["-tag:v", "hvc1"]);
            }
            if !filters.is_empty() {
                push(&["-vf", &filters.join(",")]);
            }
        }
        push(match s.audio.as_str() {
            "copy" => &["-c:a", "copy"],
            "aac" => &["-c:a", "aac", "-b:a", "192k"],
            "opus" => &["-c:a", "libopus", "-b:a", "160k"],
            _ => &["-c:a", "flac"],
        });
        if s.mode == "video" {
            if s.container == "ts" {
                push(&["-metadata", &format!("service_provider={TS_PROVIDER}")]);
                push(&[
                    "-metadata",
                    &format!("service_name=fnos-source:{source_id}"),
                ]);
            } else {
                push(&["-metadata", &format!("{VIDEO_TAG}={VIDEO_MARKER}")]);
                push(&["-metadata", &format!("{SOURCE_TAG}={source_id}")]);
            }
            match s.container.as_str() {
                "mp4" if s.audio == "copy" => push(&["-movflags", "+faststart+use_metadata_tags"]),
                "mp4" | "mov" => push(&["-movflags", "+use_metadata_tags"]),
                _ => {}
            }
        } else {
            push(&["-metadata", &format!("{VIDEO_TAG}=")]);
            push(&["-metadata", &format!("{SOURCE_TAG}=")]);
        }
        push(&[
            "-threads:a",
            &cores,
            "-sn",
            "-dn",
            "-map_chapters",
            "-1",
            "-f",
            s.format().0,
            "/proc/self/fd/4",
        ]);
        let duration = info.format.duration.parse().unwrap_or_default();
        let command = if let Some((_, device)) = hardware {
            device.command(&self.ffmpeg, &args)
        } else {
            media_command(&self.ffmpeg, &args)
        };
        let (_, stderr) = run_with_stderr(
            command,
            &s.cpu,
            &[input, output],
            control.cancel,
            None,
            Some((duration, control)),
        )
        .await
        .context("FFmpeg 转码失败")?;
        Ok(has_decode_error(&stderr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn detects_mux_non_monotonic_dts_error() {
        let log = "Non-monotonic DTS; previous: 9816576, current: 9791488; Error submitting a packet to the muxer: Invalid argument";
        assert!(has_mux_timestamp_error(log));
        assert!(!has_mux_timestamp_error(
            "Non-monotonic DTS; previous: 1, current: 0;"
        ));
        assert!(!has_mux_timestamp_error("corrupt decoded frame"));
    }

    #[tokio::test]
    async fn verify_video_ignores_null_muxer_timestamp_errors() {
        let directory = tempfile::tempdir().unwrap();
        let input_path = directory.path().join("sample.mp4");
        fs::write(&input_path, b"").unwrap();
        let input = File::open(&input_path).unwrap();
        let script = |name: &str, stderr: &str| {
            let path = directory.path().join(name);
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\nprintf 'frame=10\\nprogress=end\\n'\nprintf '%s\\n' '{stderr}' >&2\nexit 0\n"
                ),
            )
            .unwrap();
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
            path
        };
        let warning = script(
            "warning",
            "[null @ 0x0] Application provided invalid, non monotonically increasing dts to muxer in stream 0: 82 >= 82\n    Last message repeated 2 times",
        );
        let engine = Engine {
            ffmpeg: warning,
            ..Engine::default()
        };
        engine
            .verify_video(
                "balanced",
                &input,
                &MediaInfo::default(),
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap();

        let decoder_error = script(
            "decoder-error",
            "Error while decoding stream #0:0: Invalid data found when processing input",
        );
        let engine = Engine {
            ffmpeg: decoder_error,
            ..Engine::default()
        };
        let error = engine
            .verify_video(
                "balanced",
                &input,
                &MediaInfo::default(),
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("成品存在解码错误"), "{error}");
    }

    #[tokio::test]
    async fn verify_video_reports_progress() {
        let directory = tempfile::tempdir().unwrap();
        let input_path = directory.path().join("sample.mp4");
        fs::write(&input_path, b"").unwrap();
        let input = File::open(&input_path).unwrap();
        let script = directory.path().join("progress");
        fs::write(
            &script,
            "#!/bin/sh\nprintf 'frame=10\\nout_time_us=20000000\\nprogress=end\\n'\nexit 0\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let engine = Engine {
            ffmpeg: script,
            ..Engine::default()
        };
        let mut info = MediaInfo::default();
        info.format.duration = "20".into();
        let reports = std::sync::Mutex::new(Vec::new());
        engine
            .verify_video(
                "balanced",
                &input,
                &info,
                &CancellationToken::new(),
                Some(&|value| reports.lock().unwrap().push(value.percent)),
            )
            .await
            .unwrap();
        assert!(
            reports
                .lock()
                .unwrap()
                .iter()
                .any(|percent| *percent > 90.0)
        );
    }

    #[test]
    fn hardware_selection_uses_the_requested_backend_and_keeps_legacy_vaapi() {
        let engine = Engine {
            vaapi: HardwareDevice {
                codecs: vec!["hevc", "vp9"],
                ..HardwareDevice::default()
            },
            qsv: HardwareDevice {
                device: "/dev/dri/renderD129".into(),
                codecs: vec!["hevc"],
                ..HardwareDevice::default()
            },
            ..Engine::default()
        };
        let mut settings: Settings =
            serde_json::from_str(r#"{"codec":"hevc","hardware":true}"#).unwrap();
        assert_eq!(
            engine.hardware_device(&settings).unwrap().unwrap().0,
            HardwareMethod::Vaapi
        );
        settings.hardware_method = Some(HardwareMethod::Qsv);
        let (method, device) = engine.hardware_device(&settings).unwrap().unwrap();
        assert_eq!(method, HardwareMethod::Qsv);
        assert_eq!(
            device.device_args(method),
            [
                "-init_hw_device",
                "vaapi=va:/dev/dri/renderD129",
                "-init_hw_device",
                "qsv=qs@va",
                "-filter_hw_device",
                "qs"
            ]
        );
        assert_eq!(
            method.encoder_args("hevc", 1),
            ["-c:v", "hevc_qsv", "-q:v", "26"]
        );
        let serialized = serde_json::to_value(&settings).unwrap();
        assert_eq!(serialized["hardwareMethod"], "qsv");
        settings.codec = "vp9".into();
        assert!(engine.check_hardware(&settings).is_err());
        let advertised = serde_json::to_value(&engine).unwrap();
        assert_eq!(
            advertised["hardwareCodecs"],
            serde_json::json!(["hevc", "vp9"])
        );
        assert_eq!(advertised["qsvCodecs"], serde_json::json!(["hevc"]));
    }

    #[tokio::test]
    async fn reports_written_bytes_without_advancing_timestamp() {
        let data = b"total_size=N/A\nout_time_us=N/A\nprogress=continue\n\
                     total_size=0\nout_time_us=0\nprogress=continue\n\
                     total_size=1024\nout_time_us=1000000\nprogress=continue\n\
                     out_time_us=1000000\ntotal_size=2048\nprogress=continue\n\
                     total_size=N/A\nout_time_us=N/A\nprogress=end\n";
        let reports = std::sync::Mutex::new(Vec::new());
        read_stdout(
            &data[..],
            Some((4.0, &|report| {
                reports
                    .lock()
                    .unwrap()
                    .push((report.percent, report.written_bytes));
            })),
            &mut watch::channel(false).1,
        )
        .await
        .unwrap();
        assert_eq!(
            reports.into_inner().unwrap(),
            [
                (0.0, None),
                (0.0, Some(0)),
                (25.0, Some(1024)),
                (25.0, Some(2048)),
                (25.0, Some(2048)),
            ]
        );
    }

    #[tokio::test]
    async fn cpu_duty_cycle() {
        let python = Path::new("/usr/bin/python3");
        if !python.is_file() {
            return;
        }
        let mode = if cpu_count() == 1 {
            "balanced"
        } else {
            "background"
        };
        let (_, duty) = cpu_limit(mode, cpu_count());
        let sample = "import time\nend = time.monotonic() + 1.2\nwhile time.monotonic() < end: pass\nprint(time.process_time())";
        let cancel = CancellationToken::new();
        let result = run(
            media_command(python, &["-c".into(), sample.into()]),
            mode,
            &[],
            &cancel,
            None,
            None,
        )
        .await
        .unwrap();
        let cpu = std::str::from_utf8(&result)
            .unwrap()
            .trim()
            .parse::<f64>()
            .unwrap();
        assert!(
            cpu > 0.02 && cpu < 1.2 * duty as f64 / 100.0 + 0.10,
            "{mode}: {cpu}s CPU"
        );
        eprintln!("{mode}: {cpu:.3}s CPU in 1.2s");
    }

    #[tokio::test]
    async fn reports_termination_signal_with_stderr() {
        let args = [
            "-c".into(),
            "echo 'libva info: va_openDriver() returns 0' >&2; kill -KILL $$".into(),
        ];
        let error = run(
            media_command(Path::new("/bin/sh"), &args),
            "balanced",
            &[],
            &CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("signal: 9"), "{error}");
        assert!(error.contains("va_openDriver() returns 0"), "{error}");
    }

    #[tokio::test]
    async fn cpu_and_cancel() {
        assert_eq!(cpu_limit("balanced", 1), (1, 50));
        assert_eq!(cpu_limit("background", 16), (1, 25));
        let cancel = CancellationToken::new();
        let output = run(
            media_command(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "grep Cpus_allowed_list /proc/self/status".into(),
                ],
            ),
            "background",
            &[],
            &cancel,
            None,
            None,
        )
        .await
        .unwrap();
        let output = String::from_utf8_lossy(&output);
        assert!(
            output
                .split_whitespace()
                .last()
                .unwrap()
                .parse::<usize>()
                .is_ok(),
            "{output}"
        );
        let args = ["-c".into(), "sleep 20 & wait".into()];
        let (result, ()) = tokio::join!(
            run(
                media_command(Path::new("/bin/sh"), &args),
                "background",
                &[],
                &cancel,
                None,
                None
            ),
            async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                cancel.cancel();
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "任务已取消");
    }
}
