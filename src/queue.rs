use crate::{
    access::{Access, fd_path, open_path, open_source},
    engine::{
        EncodeControl, EncodeProgress, Engine, MediaInfo, Settings, has_decode_error,
        has_mux_timestamp_error,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    owner: u32,
    input: String,
    settings: Settings,
    engine: String,
    status: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    verifying: bool,
    #[serde(skip_serializing_if = "is_zero")]
    force_reencode: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    result: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(skip_serializing_if = "is_zero")]
    source_deleted: bool,
    #[serde(skip_serializing_if = "is_zero")]
    progress: f64,
    #[serde(skip_serializing_if = "is_zero", skip_deserializing)]
    speed: f64,
    #[serde(skip_serializing_if = "Option::is_none", skip_deserializing)]
    eta_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", skip_deserializing)]
    written_bytes: Option<u64>,
    #[serde(skip_serializing_if = "is_zero", skip_deserializing)]
    can_pause: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pause_override: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_bytes: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    publish: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    part: String,
    #[serde(skip_serializing_if = "is_zero")]
    device: u64,
    #[serde(skip_serializing_if = "is_zero")]
    inode: u64,
    #[serde(skip_serializing_if = "is_zero")]
    copy_size: u64,
    #[serde(skip_serializing_if = "is_zero")]
    output_incomplete: bool,
}

fn is_zero<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

#[derive(Clone, Deserialize, Serialize)]
struct State {
    engine: String,
    jobs: Vec<Job>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    paused_owners: BTreeSet<u32>,
}

struct Active {
    id: String,
    owner: u32,
    cancel: CancellationToken,
    pause: watch::Sender<bool>,
    encoding: bool,
    paused: bool,
}

struct Shared {
    state: State,
    active: Option<Active>,
    revisions: BTreeMap<u32, u64>,
}

pub struct Queue {
    data: PathBuf,
    pub access: Access,
    pub engines: BTreeMap<String, Engine>,
    shared: Mutex<Shared>,
    wake: Notify,
    instance: Uuid,
}

impl Job {
    fn waiting(
        owner: u32,
        input: String,
        settings: Settings,
        engine: String,
        force_reencode: bool,
    ) -> Self {
        Self {
            id: Uuid::new_v4().simple().to_string(),
            owner,
            input,
            settings,
            engine,
            force_reencode,
            status: "waiting".into(),
            ..Self::default()
        }
    }

    fn forget_publish(&mut self) {
        self.publish.clear();
        self.copy_size = 0;
        self.output_incomplete = false;
        if self.part.is_empty() {
            self.forget_part();
        }
    }

    fn forget_part(&mut self) {
        self.part.clear();
        self.device = 0;
        self.inode = 0;
    }

    fn done(&mut self) {
        self.result = Path::new(self.directory())
            .join(&self.publish)
            .to_string_lossy()
            .into_owned();
        self.status = "done".into();
        self.error.clear();
        self.progress = 100.0;
        self.verifying = false;
        self.output_bytes = Some(self.copy_size);
        self.forget_publish();
    }

    fn directory(&self) -> &str {
        directory(&self.input, &self.settings)
    }

    fn is_held(&self, paused_owners: &BTreeSet<u32>) -> bool {
        self.pause_override
            .unwrap_or_else(|| paused_owners.contains(&self.owner))
    }

    fn output_name(&self, ext: &str, suffix: &str, attempt: usize) -> String {
        let tail = if attempt == 1 {
            format!("_{suffix}.{ext}")
        } else {
            format!("_{suffix}-{attempt}.{ext}")
        };
        self.fit_name(&tail)
    }

    fn fit_name(&self, tail: &str) -> String {
        let basename = self.input.rsplit('/').next().unwrap_or_default();
        let stem = basename.rsplit_once('.').map_or(basename, |(stem, _)| stem);
        let mut limit = stem.len().min(255 - tail.len());
        while !stem.is_char_boundary(limit) {
            limit -= 1;
        }
        format!("{}{tail}", &stem[..limit])
    }

    fn matches_output(&self, meta: &Metadata) -> bool {
        meta.is_file() && meta.dev() == self.device && meta.ino() == self.inode
    }
}

impl Shared {
    fn changed(&mut self, owner: u32) {
        *self.revisions.entry(owner).or_default() += 1;
    }
}

pub fn directory<'a>(input: &'a str, settings: &'a Settings) -> &'a str {
    if !settings.output.is_empty() {
        return &settings.output;
    }
    Path::new(input)
        .parent()
        .and_then(Path::to_str)
        .unwrap_or("/")
}

fn completed_normally(job: &Job) -> bool {
    matches!(job.status.as_str(), "done" | "skipped") && job.error.is_empty()
}

fn clearable_abnormal(job: &Job) -> bool {
    matches!(job.status.as_str(), "failed" | "canceled")
        || (matches!(job.status.as_str(), "done" | "skipped") && !job.error.is_empty())
}

impl Queue {
    pub fn open(
        data: PathBuf,
        access: Access,
        engines: BTreeMap<String, Engine>,
        preferred: &str,
    ) -> Result<Self> {
        let mut state: State = match File::open(data.join("queue.json")) {
            Ok(file) => {
                serde_json::from_reader(io::BufReader::new(file)).context("读取转换队列")?
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => State {
                engine: preferred.into(),
                jobs: Vec::new(),
                paused_owners: BTreeSet::new(),
            },
            Err(err) => return Err(err.into()),
        };
        let mut changed = false;
        if !engines.contains_key(&state.engine) {
            state.engine = preferred.into();
            changed = true;
        }
        for job in &mut state.jobs {
            if job.status == "waiting" && !engines.contains_key(&job.engine) {
                job.engine = preferred.into();
                changed = true;
            }
            if job.status == "running" {
                recover(job, access.valid(job.directory()));
                changed = true;
            }
        }
        if changed {
            save(&data, &state)?;
        }
        Ok(Self {
            data,
            access,
            engines,
            shared: Mutex::new(Shared {
                state,
                active: None,
                revisions: BTreeMap::new(),
            }),
            wake: Notify::new(),
            instance: Uuid::new_v4(),
        })
    }

    pub fn engine(&self) -> String {
        self.shared.lock().unwrap().state.engine.clone()
    }

    pub fn set_engine(&self, engine: String) -> Result<()> {
        let mut shared = self.shared.lock().unwrap();
        let mut next = shared.state.clone();
        next.engine = engine;
        self.commit(&mut shared, next)
    }

    pub fn list(&self, owner: u32, version: Option<&str>) -> (String, Option<Vec<Job>>, bool) {
        let shared = self.shared.lock().unwrap();
        let revision = shared.revisions.get(&owner).copied().unwrap_or_default();
        let etag = format!("\"{}-{owner}-{revision}\"", self.instance.simple());
        let paused = shared.state.paused_owners.contains(&owner);
        if version == Some(etag.as_str()) {
            return (etag, None, paused);
        }
        let jobs = shared
            .state
            .jobs
            .iter()
            .filter(|job| job.owner == owner)
            .cloned()
            .map(|mut job| {
                job.forget_part();
                job.forget_publish();
                if let Some(active) = shared.active.as_ref().filter(|active| active.id == job.id) {
                    job.can_pause = active.encoding;
                    if active.paused {
                        job.status = "paused".into();
                    }
                }
                job
            })
            .collect();
        (etag, Some(jobs), paused)
    }

    pub fn set_paused(&self, owner: u32, paused: bool) -> Result<()> {
        let mut shared = self.shared.lock().unwrap();
        let mut next = shared.state.clone();
        let mut changed = if paused {
            next.paused_owners.insert(owner)
        } else {
            next.paused_owners.remove(&owner)
        };
        for job in next.jobs.iter_mut().filter(|job| job.owner == owner) {
            changed |= job.pause_override.take().is_some();
        }
        if changed {
            self.commit(&mut shared, next)?;
        }
        if let Some(active) = shared
            .active
            .as_ref()
            .filter(|active| active.owner == owner)
        {
            active.pause.send_if_modified(|value| {
                let changed = *value != paused;
                *value = paused;
                changed
            });
        }
        shared.changed(owner);
        self.wake.notify_one();
        Ok(())
    }

    pub fn cancel_all(&self, owner: u32) -> Result<()> {
        let mut shared = self.shared.lock().unwrap();
        let mut next = shared.state.clone();
        let mut changed = false;
        for job in next
            .jobs
            .iter_mut()
            .filter(|job| job.owner == owner && job.status == "waiting")
        {
            job.status = "canceled".into();
            job.pause_override = None;
            changed = true;
        }
        if changed {
            self.commit(&mut shared, next)?;
            shared.changed(owner);
        }
        if let Some(active) = shared
            .active
            .as_ref()
            .filter(|active| active.owner == owner)
        {
            active.cancel.cancel();
        }
        Ok(())
    }

    pub fn add(
        &self,
        owner: u32,
        inputs: Vec<String>,
        settings: Settings,
        force_reencode: bool,
    ) -> Result<usize> {
        let mut shared = self.shared.lock().unwrap();
        self.engines
            .get(&shared.state.engine)
            .filter(|engine| engine.ready)
            .context("当前转码引擎不可用")?
            .check_hardware(&settings)?;
        let count = inputs.len();
        let mut next = shared.state.clone();
        let engine = next.engine.clone();
        next.jobs.extend(inputs.into_iter().map(|input| {
            Job::waiting(
                owner,
                input,
                settings.clone(),
                engine.clone(),
                force_reencode,
            )
        }));
        self.commit(&mut shared, next)?;
        shared.changed(owner);
        self.wake.notify_one();
        Ok(count)
    }

    // None identifies a missing or out-of-scope task or action.
    pub fn action(&self, owner: u32, id: &str, action: &str) -> Result<Option<()>> {
        let mut shared = self.shared.lock().unwrap();
        if matches!(action, "pause" | "resume") {
            let Some(index) = shared
                .state
                .jobs
                .iter()
                .position(|job| job.id == id && job.owner == owner)
            else {
                return Ok(None);
            };
            let pause = action == "pause";
            let active = shared.active.as_ref().filter(|active| {
                active.id == id
                    && !active.cancel.is_cancelled()
                    && (active.encoding || (!pause && *active.pause.borrow()))
            });
            ensure!(
                shared.state.jobs[index].status == "waiting" || active.is_some(),
                "当前任务阶段无法暂停或继续"
            );
            let pause_override =
                (pause != shared.state.paused_owners.contains(&owner)).then_some(pause);
            if shared.state.jobs[index].pause_override != pause_override {
                let mut next = shared.state.clone();
                next.jobs[index].pause_override = pause_override;
                self.commit(&mut shared, next)?;
                shared.changed(owner);
            }
            if let Some(active) = shared.active.as_ref().filter(|active| active.id == id) {
                active.pause.send_if_modified(|value| {
                    let changed = *value != pause;
                    *value = pause;
                    changed
                });
            }
            self.wake.notify_one();
            return Ok(Some(()));
        }
        let mut next = shared.state.clone();
        if matches!(action, "clear" | "clear-abnormal") {
            let abnormal = action == "clear-abnormal";
            next.jobs.retain(|job| {
                job.owner != owner
                    || if abnormal {
                        !clearable_abnormal(job)
                    } else {
                        !completed_normally(job)
                    }
            });
        } else {
            let Some(index) = next
                .jobs
                .iter()
                .position(|job| job.owner == owner && job.id == id)
            else {
                return Ok(None);
            };
            let job = &mut next.jobs[index];
            match (action, job.status.as_str()) {
                ("cancel", "waiting") => {
                    job.status = "canceled".into();
                    job.pause_override = None;
                }
                ("cancel", "running")
                    if shared.active.as_ref().is_some_and(|active| active.id == id) =>
                {
                    shared.active.as_ref().unwrap().cancel.cancel();
                    return Ok(Some(()));
                }
                ("retry", "failed" | "canceled") | ("reencode", "skipped") => {
                    self.engines
                        .get(&next.engine)
                        .filter(|engine| engine.ready)
                        .context("当前转码引擎不可用")?
                        .check_hardware(&job.settings)?;
                    let old = next.jobs.remove(index);
                    let mut retry = Job::waiting(
                        owner,
                        old.input,
                        old.settings,
                        next.engine.clone(),
                        old.force_reencode || action == "reencode",
                    );
                    retry.part = old.part;
                    retry.device = old.device;
                    retry.inode = old.inode;
                    next.jobs.push(retry);
                }
                ("delete", status) if !matches!(status, "waiting" | "running") => {
                    next.jobs.remove(index);
                }
                ("cancel" | "retry" | "reencode" | "delete", _) => {
                    bail!("当前任务状态不支持此操作")
                }
                _ => return Ok(None),
            }
        }
        self.commit(&mut shared, next)?;
        shared.changed(owner);
        self.wake.notify_one();
        Ok(Some(()))
    }

    fn commit(&self, shared: &mut Shared, next: State) -> Result<()> {
        save(&self.data, &next).context("保存转换队列失败")?;
        shared.state = next;
        Ok(())
    }

    fn replace(&self, shared: &mut Shared, mut job: Job) -> Result<()> {
        let mut next = shared.state.clone();
        let existing = next
            .jobs
            .iter_mut()
            .find(|item| item.id == job.id)
            .context("任务不存在")?;
        let owner = job.owner;
        if job.status == "running" {
            job.pause_override = existing.pause_override;
            job.progress = job.progress.max(existing.progress);
            job.speed = existing.speed;
            job.eta_seconds = existing.eta_seconds;
            job.written_bytes = existing.written_bytes;
        } else {
            job.pause_override = None;
        }
        *existing = job;
        self.commit(shared, next)?;
        shared.changed(owner);
        Ok(())
    }

    fn start_next(
        &self,
        stop: &CancellationToken,
    ) -> Result<Option<(Job, CancellationToken, watch::Receiver<bool>)>> {
        let mut shared = self.shared.lock().unwrap();
        let Some(mut job) = shared
            .state
            .jobs
            .iter()
            .find(|job| job.status == "waiting" && !job.is_held(&shared.state.paused_owners))
            .cloned()
        else {
            return Ok(None);
        };
        job.status = "running".into();
        self.replace(&mut shared, job.clone())?;
        let cancel = stop.child_token();
        let (pause, control) = watch::channel(false);
        shared.active = Some(Active {
            id: job.id.clone(),
            owner: job.owner,
            cancel: cancel.clone(),
            pause,
            encoding: false,
            paused: false,
        });
        Ok(Some((job, cancel, control)))
    }

    pub async fn worker(self: Arc<Self>, stop: CancellationToken) {
        while !stop.is_cancelled() {
            let (mut job, cancel, pause) = match self.start_next(&stop) {
                Ok(Some(task)) => task,
                Ok(None) => {
                    tokio::select! { _ = stop.cancelled() => return, _ = self.wake.notified() => {} }
                    continue;
                }
                Err(err) => {
                    eprintln!("{err:#}");
                    tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
                    continue;
                }
            };
            let result = self.transcode(&mut job, &cancel, pause).await;
            job.verifying = false;
            {
                let mut shared = self.shared.lock().unwrap();
                shared.active = None;
                if let Err(err) = result {
                    job.forget_publish();
                    job.status = "failed".into();
                    job.error = format!("{err:#}");
                    if stop.is_cancelled() {
                        job.error = "服务停止，可重新尝试".into();
                    } else if cancel.is_cancelled() {
                        job.status = "canceled".into();
                        job.error.clear();
                    }
                }
            }
            loop {
                let saved = self.replace(&mut self.shared.lock().unwrap(), job.clone());
                match saved {
                    Ok(()) => break,
                    Err(err) => eprintln!("保存转码结果失败: {err:#}"),
                }
                tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
            }
        }
    }

    async fn check_paths(&self, job: &Job, output: bool, cancel: &CancellationToken) -> Result<()> {
        let check = timeout(
            Duration::from_secs(30),
            self.access
                .check_job(job.owner, &job.input, output.then(|| job.directory())),
        );
        tokio::select! {
            result = check => result.context("检查文件权限超时")?,
            _ = cancel.cancelled() => bail!("任务已取消"),
        }
    }

    async fn begin_encoding(
        &self,
        owner: u32,
        cancel: &CancellationToken,
        pause: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        loop {
            {
                let mut shared = self.shared.lock().unwrap();
                ensure!(!cancel.is_cancelled(), "任务已取消");
                if !*pause.borrow_and_update() {
                    shared.active.as_mut().unwrap().encoding = true;
                    shared.changed(owner);
                    return Ok(());
                }
            }
            tokio::select! {
                change = pause.changed() => change?,
                _ = cancel.cancelled() => bail!("任务已取消"),
            }
        }
    }

    async fn transcode(
        &self,
        job: &mut Job,
        cancel: &CancellationToken,
        mut pause: watch::Receiver<bool>,
    ) -> Result<()> {
        let engine = self
            .engines
            .get(&job.engine)
            .filter(|e| e.ready)
            .with_context(|| {
                let reason = self
                    .engines
                    .get(&job.engine)
                    .map_or("", |e| e.error.as_str());
                format!("所选转码引擎不可用：{reason}")
            })?;
        let directory = job.directory().to_owned();
        self.check_paths(job, false, cancel).await?;
        let input = open_source(&job.input).with_context(|| format!("打开源文件 {}", job.input))?;
        let input_metadata = input.metadata()?;
        let info = engine.probe(&job.settings.cpu, &input, cancel).await?;
        let skip = job.settings.mode == "video" && !job.force_reencode && info.already_transcoded();
        self.check_paths(job, !skip, cancel).await?;
        ensure!(
            same_file(&input_metadata, &open_source(&job.input)?.metadata()?),
            "源文件在开始转码前已变更"
        );
        if skip {
            let mut shared = self.shared.lock().unwrap();
            ensure!(!cancel.is_cancelled(), "任务已取消");
            job.status = "skipped".into();
            shared.active = None;
            return Ok(());
        }
        let delete_source = job.settings.delete_source && job.settings.mode == "video";
        let delete_after_recovery = job.settings.delete_source_after_recovery;
        let options = engine.output_settings(job.settings.clone(), &job.input, &info);
        job.input_bytes = Some(input_metadata.len());
        let parent = open_path(&directory, libc::O_RDONLY | libc::O_DIRECTORY)
            .with_context(|| format!("打开输出目录 {directory}"))?;
        self.clean_previous_parts(job, &parent, cancel)?;
        let (_, ext, suffix) = options.format();
        let source_id = if options.mode == "video" {
            let identity = format!(
                "{}\0{}\0{}:{}",
                job.input,
                input_metadata.len(),
                input_metadata.mtime(),
                input_metadata.mtime_nsec()
            );
            format!("{:x}", Sha256::digest(identity))
        } else {
            String::new()
        };
        if options.mode == "video"
            && !job.force_reencode
            && let Some(result) = self
                .existing_target(
                    job,
                    &options,
                    &info,
                    &input_metadata,
                    &source_id,
                    &parent,
                    cancel,
                )
                .await?
        {
            let source_now = open_source(&job.input)?.metadata()?;
            ensure!(
                same_file(&input_metadata, &source_now)
                    && input_metadata.len() == source_now.len()
                    && input_metadata.modified()? == source_now.modified()?,
                "源文件在检查成品期间已变更"
            );
            let mut shared = self.shared.lock().unwrap();
            ensure!(!cancel.is_cancelled(), "任务已取消");
            job.result = result;
            job.status = "skipped".into();
            shared.active = None;
            return Ok(());
        }
        let part = job.fit_name(&format!("_{suffix}.{ext}.{}.part", job.id));
        let path = PathBuf::from(fd_path(&parent)).join(&part);
        ensure!(!cancel.is_cancelled(), "任务已取消");
        // shortcut: a crash before the inode is saved can leave an empty .part, use unnamed staging if this recurs
        let output = OpenOptions::new()
            .read(delete_source)
            .write(true)
            .create_new(true)
            .mode(0o666)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .with_context(|| format!("创建临时输出文件 {part}"))?;
        let created = output.metadata()?;
        job.part = part;
        job.device = created.dev();
        job.inode = created.ino();
        job.output_incomplete = true;

        let mut recovered_decode_error = false;
        let mut mux_timestamp_retry = false;
        let result = async {
            self.replace(&mut self.shared.lock().unwrap(), job.clone())?;
            self.begin_encoding(job.owner, cancel, &mut pause).await?;
            let encode = async |settings: &Settings, pause| {
                engine
                    .encode(
                        settings,
                        &info,
                        &input,
                        &output,
                        &source_id,
                        EncodeControl {
                            cancel,
                            pause,
                            paused: &|paused| {
                                let mut shared = self.shared.lock().unwrap();
                                let active = shared.active.as_mut().unwrap();
                                active.paused = paused;
                                if let Some(current) =
                                    shared.state.jobs.iter_mut().find(|item| item.id == job.id)
                                {
                                    current.speed = 0.0;
                                    current.eta_seconds = None;
                                }
                                shared.changed(job.owner);
                            },
                            update: &|value: EncodeProgress| {
                                let mut shared = self.shared.lock().unwrap();
                                if let Some(current) =
                                    shared.state.jobs.iter_mut().find(|item| item.id == job.id)
                                    && (value.percent > current.progress
                                        || value.speed != current.speed
                                        || value.eta_seconds != current.eta_seconds
                                        || value.written_bytes != current.written_bytes)
                                {
                                    current.progress = current.progress.max(value.percent);
                                    current.speed = value.speed;
                                    current.eta_seconds = value.eta_seconds;
                                    current.written_bytes = value.written_bytes;
                                    shared.changed(job.owner);
                                }
                            },
                        },
                    )
                    .await
            };
            let mut encoding = encode(&options, pause.clone()).await;
            if delete_source
                && encoding
                    .as_ref()
                    .is_err_and(|err| has_mux_timestamp_error(&err.root_cause().to_string()))
            {
                ensure!(!cancel.is_cancelled(), "任务已取消");
                output.set_len(0).context("清空临时输出文件")?;
                {
                    let mut shared = self.shared.lock().unwrap();
                    if let Some(current) =
                        shared.state.jobs.iter_mut().find(|item| item.id == job.id)
                    {
                        current.progress = 0.0;
                        current.speed = 0.0;
                        current.eta_seconds = None;
                        current.written_bytes = None;
                        current.error = "封装时间戳异常，正在让 FFmpeg 自动修正".into();
                    }
                    shared.changed(job.owner);
                }
                let mut settings = options.clone();
                settings.delete_source = false;
                encoding = encode(&settings, pause.clone())
                    .await
                    .context("让 FFmpeg 修正时间戳时转码失败");
                mux_timestamp_retry = true;
            }
            let mut retried = false;
            if delete_source
                && encoding
                    .as_ref()
                    .is_err_and(|err| has_decode_error(&err.root_cause().to_string()))
            {
                ensure!(!cancel.is_cancelled(), "任务已取消");
                output.set_len(0).context("清空临时输出文件")?;
                {
                    let mut shared = self.shared.lock().unwrap();
                    if let Some(current) =
                        shared.state.jobs.iter_mut().find(|item| item.id == job.id)
                    {
                        current.progress = 0.0;
                        current.speed = 0.0;
                        current.eta_seconds = None;
                        current.written_bytes = None;
                        current.error = if delete_after_recovery {
                            "源视频有解码错误，正在尝试容错转码"
                        } else {
                            "源视频有解码错误，正在尝试继续转码，原片将保留"
                        }
                        .into();
                    }
                    shared.changed(job.owner);
                }
                let mut settings = options.clone();
                settings.delete_source = false;
                encoding = encode(&settings, pause)
                    .await
                    .context("兼容损坏帧的转码重试失败");
                retried = true;
            }
            {
                let mut shared = self.shared.lock().unwrap();
                let active = shared.active.as_mut().unwrap();
                active.encoding = false;
                active.paused = false;
                shared.changed(job.owner);
            }
            recovered_decode_error = encoding? || retried;
            let output_info = if delete_source {
                let output_info = engine.probe(&options.cpu, &output, cancel).await?;
                ensure!(output_info.already_transcoded(), "成品未通过视频检查");
                Some(output_info)
            } else {
                None
            };
            let file = output.try_clone()?;
            tokio::task::spawn_blocking(move || file.sync_all().context("同步输出文件")).await??;
            self.check_paths(job, true, cancel).await?;
            ensure!(
                same_file(&input.metadata()?, &open_source(&job.input)?.metadata()?),
                "源文件在转码期间已变更"
            );
            let current = open_path(&directory, libc::O_PATH | libc::O_DIRECTORY)?;
            ensure!(
                same_file(&parent.metadata()?, &current.metadata()?),
                "输出目录在转码期间已变更"
            );
            let size = output.metadata()?.len();
            ensure!(size > 0, "转码输出为空");
            job.copy_size = size;
            job.output_incomplete = false;
            let mut attempt = 0;
            loop {
                attempt += 1;
                let mut shared = self.shared.lock().unwrap();
                ensure!(!cancel.is_cancelled(), "任务已取消");
                job.publish = job.output_name(ext, suffix, attempt);
                let destination = path.with_file_name(&job.publish);
                match fs::symlink_metadata(&destination) {
                    Ok(_) => continue,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err).context("检查成品文件名"),
                }
                self.replace(&mut shared, job.clone())?;
                let current = fs::symlink_metadata(&path).context("读取临时输出状态")?;
                ensure!(
                    job.matches_output(&current) && current.len() == size,
                    "输出文件在转码期间已变更"
                );
                match publish_output(&parent, &path, &destination) {
                    Ok(()) => {
                        let published =
                            fs::symlink_metadata(&destination).context("读取成品状态")?;
                        ensure!(
                            job.matches_output(&published) && published.len() == size,
                            "成品文件在发布期间已变更"
                        );
                        if !recovered_decode_error || !delete_after_recovery {
                            shared.active = None;
                        }
                        return Ok(output_info);
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        let message = "发布成品失败，输出目录需支持不覆盖的改名或硬链接";
                        return Err(err).context(message);
                    }
                }
            }
        }
        .await;
        match remove_output(job, &path) {
            Ok(()) => job.part.clear(),
            Err(err) => eprintln!("清理临时输出文件 {}：{err}", job.part),
        }
        if let Ok(Some(output_info)) = &result
            && (!recovered_decode_error || delete_after_recovery)
        {
            let deletion = async {
                ensure!(
                    !info.has_unmapped_content(),
                    "原片含有成品未保留的轨道或章节"
                );
                let verified = output.metadata()?;
                if recovered_decode_error || mux_timestamp_retry {
                    {
                        let mut shared = self.shared.lock().unwrap();
                        if let Some(current) =
                            shared.state.jobs.iter_mut().find(|item| item.id == job.id)
                        {
                            current.written_bytes = Some(job.copy_size);
                            current.progress = 0.0;
                            current.speed = 0.0;
                            current.eta_seconds = None;
                            current.verifying = true;
                            current.error.clear();
                        }
                        shared.changed(job.owner);
                    }
                    ensure!(
                        output_info.matches_video(suffix, &info),
                        "成品编码或时长与预期不符"
                    );
                    let job_id = job.id.clone();
                    let owner = job.owner;
                    let update = |value: EncodeProgress| {
                        let mut shared = self.shared.lock().unwrap();
                        if let Some(current) =
                            shared.state.jobs.iter_mut().find(|item| item.id == job_id)
                            && value.percent > current.progress
                        {
                            current.progress = value.percent;
                            shared.changed(owner);
                        }
                    };
                    engine
                        .verify_video(&options.cpu, &output, output_info, cancel, Some(&update))
                        .await
                        .context("成品完整解码检查失败")?;
                }
                let dir = parent.try_clone()?;
                tokio::task::spawn_blocking(move || dir.sync_all())
                    .await?
                    .context("同步成品目录失败")?;
                self.delete_source(job, &input_metadata, &parent, &verified, cancel)
                    .await
            }
            .await;
            job.done();
            match deletion {
                Ok(()) => {
                    job.source_deleted = true;
                    if recovered_decode_error {
                        job.error = "源视频有解码错误，已容错转码并通过成品检查".into();
                    }
                }
                Err(err) => job.error = format!("成品已保存，未能删除原片：{err:#}"),
            }
        } else {
            if result.is_ok() {
                job.done();
                if recovered_decode_error {
                    job.error = "源视频有解码错误，成品已保存，原片已保留".into();
                }
            }
            let _ = tokio::task::spawn_blocking(move || sync_dir(&parent)).await;
        }
        result.map(|_| ())
    }

    fn clean_previous_parts(
        &self,
        job: &mut Job,
        parent: &File,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let previous: Vec<_> = self
            .shared
            .lock()
            .unwrap()
            .state
            .jobs
            .iter()
            .filter(|old| {
                old.owner == job.owner
                    && old.input == job.input
                    && old.directory() == job.directory()
                    && old.settings.mode == job.settings.mode
                    && old.settings.container == job.settings.container
                    && old.settings.format() == job.settings.format()
                    && single_name(&old.part)
                    && old.part.ends_with(".part")
            })
            .cloned()
            .collect();
        if previous.is_empty() {
            return Ok(());
        }
        let parent = PathBuf::from(fd_path(parent));
        let mut cleaned = BTreeSet::new();
        for old in &previous {
            ensure!(!cancel.is_cancelled(), "任务已取消");
            remove_output(old, &parent.join(&old.part))
                .with_context(|| format!("清理上次的临时输出文件 {}", old.part))?;
            cleaned.insert((old.part.as_str(), old.device, old.inode));
        }
        let mut shared = self.shared.lock().unwrap();
        let mut next = shared.state.clone();
        for old in &mut next.jobs {
            if old.owner == job.owner
                && cleaned.contains(&(old.part.as_str(), old.device, old.inode))
            {
                old.forget_part();
            }
        }
        self.commit(&mut shared, next)?;
        if cleaned.contains(&(job.part.as_str(), job.device, job.inode)) {
            job.forget_part();
        }
        Ok(())
    }

    async fn existing_target(
        &self,
        job: &Job,
        options: &Settings,
        input: &MediaInfo,
        original: &Metadata,
        source_id: &str,
        parent: &File,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let (_, ext, suffix) = options.format();
        let directory = Path::new(job.directory());
        let same_directory = Path::new(&job.input).parent() == Some(directory);
        let parent = PathBuf::from(fd_path(parent));
        let mut candidates = BTreeSet::new();
        // shortcut: numbered files after a gap need a queue record, index the directory if this recurs
        for attempt in 1.. {
            ensure!(!cancel.is_cancelled(), "任务已取消");
            let name = job.output_name(ext, suffix, attempt);
            match fs::symlink_metadata(parent.join(&name)) {
                Ok(meta) if meta.is_file() => {
                    candidates.insert(name);
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) => return Err(err).context("检查已有成品"),
            }
        }
        let recorded: BTreeMap<_, _> = self
            .shared
            .lock()
            .unwrap()
            .state
            .jobs
            .iter()
            .filter(|old| old.status == "done" && old.settings.codec == options.codec)
            .filter_map(|old| {
                let path = Path::new(&old.result);
                if path.parent() != Some(directory) || path.extension()?.to_str()? != ext {
                    return None;
                }
                let name = path.file_name()?.to_str()?;
                let same_source = old.input == job.input;
                (same_source || candidates.contains(name))
                    .then(|| (name.to_owned(), (same_source, old.output_bytes)))
            })
            .collect();
        candidates.extend(
            recorded
                .iter()
                .filter(|(_, (matches, _))| *matches)
                .map(|(name, _)| name.clone()),
        );
        let engine = &self.engines[&job.engine];
        for name in candidates {
            ensure!(!cancel.is_cancelled(), "任务已取消");
            let target = directory.join(&name);
            let target = target.to_str().context("已有成品路径无效")?;
            let Ok(file) = open_source(target) else {
                continue;
            };
            let meta = file.metadata()?;
            let record = recorded.get(&name);
            let expected_size = record.and_then(|(_, size)| *size);
            if same_file(original, &meta)
                || meta.len() == 0
                || expected_size.is_some_and(|size| size != meta.len())
                || meta.modified()? < original.modified()?
                || self.access.require_source(job.owner, target).await.is_err()
            {
                continue;
            }
            let Ok(info) = engine
                .probe_until(&options.cpu, &file, cancel, Duration::from_secs(5))
                .await
            else {
                continue;
            };
            let matches = match info.source_id() {
                Some(id) => id == source_id,
                None => record.map_or(same_directory, |(matches, _)| *matches),
            };
            if matches
                && info.matches_video(suffix, input)
                && (expected_size.is_some()
                    || engine
                        .verify_video(&options.cpu, &file, &info, cancel, None)
                        .await
                        .is_ok())
                && fs::symlink_metadata(parent.join(&name)).is_ok_and(|current| {
                    same_file(&meta, &current)
                        && current.len() == meta.len()
                        && current.modified().ok() == meta.modified().ok()
                })
            {
                return Ok(Some(target.to_owned()));
            }
        }
        Ok(None)
    }

    async fn delete_source(
        &self,
        job: &Job,
        original: &Metadata,
        output_parent: &File,
        verified: &Metadata,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let source = Path::new(&job.input);
        let directory = source
            .parent()
            .and_then(Path::to_str)
            .context("源目录无效")?;
        let name = source.file_name().context("源文件名无效")?;
        self.access
            .check_source_delete(job.owner, &job.input, directory)
            .await?;
        ensure!(!cancel.is_cancelled(), "服务正在停止");

        let out = open_path(job.directory(), libc::O_PATH | libc::O_DIRECTORY)?;
        ensure!(
            same_file(&out.metadata()?, &output_parent.metadata()?),
            "成品目录已变更"
        );
        let published = fs::symlink_metadata(Path::new(&fd_path(&out)).join(&job.publish))?;
        ensure!(
            job.matches_output(&published)
                && published.len() == job.copy_size
                && (published.ctime(), published.ctime_nsec())
                    == (verified.ctime(), verified.ctime_nsec()),
            "成品已变更"
        );

        let parent = open_path(directory, libc::O_PATH | libc::O_DIRECTORY)?;
        let source = Path::new(&fd_path(&parent)).join(name);
        remove_source(&source, original)
    }
}

fn publish_output(parent: &File, part: &Path, destination: &Path) -> io::Result<()> {
    let old = CString::new(part.file_name().unwrap().as_encoded_bytes())?;
    let new = CString::new(destination.file_name().unwrap().as_encoded_bytes())?;
    let fd = parent.as_raw_fd();
    if unsafe { libc::renameat2(fd, old.as_ptr(), fd, new.as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if matches!(
        err.raw_os_error(),
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
    ) {
        fs::hard_link(part, destination)
    } else {
        Err(err)
    }
}

fn remove_output(job: &Job, path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if job.matches_output(&meta) => fs::remove_file(path),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn remove_source(path: &Path, original: &Metadata) -> Result<()> {
    let current = fs::symlink_metadata(path).context("读取原片状态")?;
    ensure!(
        current.is_file()
            && same_file(original, &current)
            && original.len() == current.len()
            && original.modified()? == current.modified()?
            && (original.ctime(), original.ctime_nsec()) == (current.ctime(), current.ctime_nsec()),
        "原片在转码期间已变更"
    );
    fs::remove_file(path).context("删除原片失败")
}

fn save(data: &Path, state: &State) -> Result<()> {
    let mut file = tempfile::Builder::new()
        .prefix(".queue-")
        .tempfile_in(data)?;
    serde_json::to_writer(&mut file, state)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    let dir = File::open(data)?;
    file.persist(data.join("queue.json"))?;
    sync_dir(&dir);
    Ok(())
}

fn sync_dir(dir: &File) {
    if let Err(err) = dir.sync_all() {
        eprintln!("同步目录失败: {err}");
    }
}

fn recover(job: &mut Job, allowed: bool) {
    job.status = "failed".into();
    job.error = "服务中断，可重新尝试".into();
    job.progress = 0.0;
    job.verifying = false;
    if allowed && let Ok(dir) = open_path(job.directory(), libc::O_RDONLY | libc::O_DIRECTORY) {
        let parent = PathBuf::from(fd_path(&dir));
        if single_name(&job.publish) {
            let path = parent.join(&job.publish);
            if let Ok(meta) = fs::symlink_metadata(&path)
                && job.matches_output(&meta)
            {
                if !job.output_incomplete && (job.copy_size == 0 || job.copy_size == meta.len()) {
                    job.copy_size = meta.len();
                    job.done();
                    if job.settings.delete_source {
                        job.error = "成品已保存，服务中断，未确认原片是否删除".into();
                    }
                } else if job.part.is_empty()
                    && let Err(err) = remove_output(job, &path)
                {
                    job.error = format!("导出中断，未能清理未完成的文件 {}：{err}", job.publish);
                }
            }
        }
        clean_legacy_stage(&parent, &job.id);
        sync_dir(&dir);
    }
    job.forget_publish();
}

fn single_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

fn clean_legacy_stage(parent: &Path, id: &str) {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let stage = parent.join(format!(".fnos-transcode-{id}"));
    let Ok(dir) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&stage)
    else {
        return;
    };
    let Ok(meta) = dir.metadata() else { return };
    if meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0 {
        let media = Path::new(&fd_path(&dir)).join("media");
        if fs::symlink_metadata(&media).is_ok_and(|m| m.is_file()) {
            let _ = fs::remove_file(media);
        }
        if fs::symlink_metadata(&stage).is_ok_and(|current| same_file(&meta, &current)) {
            let _ = fs::remove_dir(stage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn clear_abnormal_only_matches_finished_error_records() {
        let job = |status: &str, error: &str| Job {
            status: status.into(),
            error: error.into(),
            ..Job::default()
        };
        for (status, error) in [
            ("failed", ""),
            ("canceled", ""),
            ("done", "未能删除原片"),
            ("skipped", "提示"),
        ] {
            assert!(clearable_abnormal(&job(status, error)));
        }
        for (status, error) in [
            ("waiting", ""),
            ("waiting", "临时提示"),
            ("running", "正在自动修正时间戳"),
            ("paused", ""),
            ("done", ""),
            ("skipped", ""),
        ] {
            assert!(!clearable_abnormal(&job(status, error)));
        }
        assert!(completed_normally(&job("done", "")));
        assert!(completed_normally(&job("skipped", "")));
        assert!(!completed_normally(&job("done", "输出处理失败")));
    }

    #[test]
    fn preserves_a_replaced_or_modified_source() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.mp4");
        fs::write(&source, b"original").unwrap();
        let open = File::open(&source).unwrap();
        let original = open.metadata().unwrap();
        fs::write(&source, b"modified").unwrap();
        assert!(remove_source(&source, &original).is_err());

        fs::rename(&source, directory.path().join("moved.mp4")).unwrap();
        fs::write(&source, b"replacement").unwrap();
        assert!(remove_source(&source, &original).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn opens_go_queue_and_recovers_legacy_publication() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        let access = Access::new(
            &data.join("permissions.sock"),
            String::new(),
            Some(data.to_str().unwrap().into()),
        )
        .unwrap();
        let engines = BTreeMap::from([
            ("system".into(), Engine::default()),
            ("bundled".into(), Engine::default()),
        ]);
        let completed = data.join("export.mp4");
        let partial = data.join("incomplete.mp4");
        let stage = data.join(".fnos-transcode-11111111111111111111111111111111");
        fs::DirBuilder::new().mode(0o700).create(&stage).unwrap();
        fs::write(stage.join("media"), b"temporary").unwrap();
        fs::write(&completed, b"complete").unwrap();
        fs::write(&partial, b"partial").unwrap();
        let interrupted = |id, file: &Path, size| {
            let meta = file.metadata().unwrap();
            json!({"id":id, "owner":42, "input":data.join("sample.mp4"),
                "settings":{"mode":"video","codec":"hevc","container":"mp4","audio":"copy","quality":"standard","resolution":0,"cpu":"balanced","output":""},
                "engine":"bundled","status":"running","progress":38.2,"publish":file.file_name().unwrap().to_str().unwrap(),
                "device":meta.dev(),"inode":meta.ino(),"copySize":size})
        };
        let fixture = json!({"engine":"bundled","jobs":[
            {"id":"queued-first","owner":42,"input":data.join("first.mp4"),
                "settings":{"mode":"video","codec":"av1","container":"mkv","audio":"copy","quality":"high","resolution":720,"cpu":"full","output":""},
                "engine":"system","status":"waiting"},
            interrupted("11111111111111111111111111111111", &completed, 8),
            interrupted("22222222222222222222222222222222", &partial, 16),
            {"id":"queued-last","owner":42,"input":data.join("last.mp4"), "status":"waiting","engine":"bundled"}
        ]});
        fs::write(
            data.join("queue.json"),
            serde_json::to_vec(&fixture).unwrap(),
        )
        .unwrap();
        let queue = Queue::open(data.to_owned(), access, engines, "system").unwrap();
        assert_eq!(queue.engine(), "bundled");
        let jobs = queue.list(42, None).1.unwrap();
        assert_eq!(jobs[0].settings.codec, "av1");
        assert_eq!(jobs[0].engine, "system");
        assert_eq!(jobs[1].status, "done");
        assert_eq!(jobs[1].result, completed.to_str().unwrap());
        assert_eq!(jobs[2].status, "failed");
        assert_eq!(jobs[3].id, "queued-last");
        assert_eq!(jobs[3].status, "waiting");
        assert!(!partial.exists());
        assert!(!stage.exists());
        assert!(queue.list(43, None).1.unwrap().is_empty());
        let persisted: Value =
            serde_json::from_reader(File::open(data.join("queue.json")).unwrap()).unwrap();
        assert_eq!(persisted["jobs"][1]["status"], "done");
        assert!(persisted["jobs"][1].get("publish").is_none());
    }

    #[test]
    fn recovers_only_the_files_owned_by_the_interrupted_job() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("clip.mp4.part");
        let destination = dir.path().join("clip.mp4");
        fs::write(&part, b"finished data").unwrap();
        let meta = part.metadata().unwrap();
        let job = Job {
            status: "running".into(),
            settings: Settings {
                output: dir.path().to_str().unwrap().into(),
                ..Settings::default()
            },
            part: "clip.mp4.part".into(),
            publish: "clip.mp4".into(),
            device: meta.dev(),
            inode: meta.ino(),
            copy_size: meta.len(),
            ..Job::default()
        };

        fs::write(&destination, b"other file").unwrap();
        let mut before = job.clone();
        recover(&mut before, true);
        assert_eq!(before.status, "failed");
        assert_eq!(before.part, "clip.mp4.part");
        assert!(part.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"other file");

        fs::remove_file(&destination).unwrap();
        fs::hard_link(&part, &destination).unwrap();
        let mut after = job;
        after.inode = part.metadata().unwrap().ino();
        recover(&mut after, true);
        assert_eq!(after.status, "done");
        assert_eq!(after.result, destination.to_str().unwrap());
        assert_eq!(fs::read(&destination).unwrap(), b"finished data");
        assert!(part.exists());
    }
}
