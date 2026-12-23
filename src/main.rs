mod access;
mod engine;
mod queue;

use access::{Access, DENIED, MAX_BATCH, Selections};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path as RoutePath, Request, State, rejection::BytesRejection},
    http::{
        HeaderMap, Method, StatusCode,
        header::{ETAG, IF_NONE_MATCH},
    },
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use engine::{Settings, cpu_count, inspect_dir, system_engine};
use queue::{Queue, directory};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    env,
    fs::{self, Metadata, OpenOptions},
    net::SocketAddr,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixListener},
    signal::unix::{SignalKind, signal},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const PREFIX: &str = "/app/video-transcode";

#[derive(Clone)]
struct App {
    queue: Arc<Queue>,
    thumbnails: Arc<Semaphore>,
    preflight: Arc<Semaphore>,
    marker_cache: Arc<Mutex<HashMap<(String, MediaFileVersion), bool>>>,
    local: bool,
}

#[derive(PartialEq, Eq, Hash)]
struct MediaFileVersion {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&Metadata> for MediaFileVersion {
    fn from(file: &Metadata) -> Self {
        Self {
            device: file.dev(),
            inode: file.ino(),
            size: file.len(),
            modified: (file.mtime(), file.mtime_nsec()),
            changed: (file.ctime(), file.ctime_nsec()),
        }
    }
}

#[derive(Clone, Copy)]
struct User {
    uid: u32,
    admin: bool,
}

fn identity(headers: &HeaderMap, local: bool) -> Option<User> {
    let mut ids = headers.get_all("x-trim-userid").iter();
    let mut admins = headers.get_all("x-trim-isadmin").iter();
    let id = ids.next();
    if local && id.is_none() {
        return Some(User {
            uid: 1000,
            admin: true,
        });
    }
    let admin = match admins.next()?.to_str().ok()? {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    let uid = id?.to_str().ok()?.parse().ok()?;
    (ids.next().is_none() && admins.next().is_none()).then_some(User { uid, admin })
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

fn rejected(status: StatusCode, err: anyhow::Error) -> Response {
    error(status, format!("{err:#}"))
}

fn decode<T: DeserializeOwned>(body: Result<Bytes, BytesRejection>) -> Result<T, Response> {
    body.ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "请求数据无效"))
}

async fn authenticate(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let Some(user) = identity(request.headers(), app.local) else {
        return error(StatusCode::UNAUTHORIZED, "请从飞牛桌面打开应用");
    };
    if request.method() == Method::POST
        && request
            .headers()
            .get("x-transcode-request")
            .is_none_or(|v| v != "1")
    {
        return error(StatusCode::FORBIDDEN, DENIED);
    }
    request.extensions_mut().insert(user);
    next.run(request).await
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut res = next.run(request).await;
    let headers = res.headers_mut();
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert(
        "content-security-policy",
        "default-src 'self'; img-src 'self' blob:; frame-ancestors 'self'; object-src 'none'; base-uri 'none'"
            .parse()
            .unwrap(),
    );
    headers.insert("cache-control", "no-store".parse().unwrap());
    res
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    ([("content-type", content_type)], Body::from(body)).into_response()
}

macro_rules! static_asset {
    ($file:literal, $content_type:literal) => {
        get(|| async { asset($content_type, include_str!(concat!("../web/", $file))) })
    };
}

fn routes(app: App) -> Router {
    let inner = Router::new()
        .route("/", static_asset!("index.html", "text/html; charset=utf-8"))
        .route(
            "/index.html",
            get(|| async { Redirect::to("/app/video-transcode/") }),
        )
        .route(
            "/app.js",
            static_asset!("app.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/style.css",
            static_asset!("style.css", "text/css; charset=utf-8"),
        )
        .route(
            "/trim-app.js",
            static_asset!("trim-app.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/auth-return.html",
            static_asset!("auth-return.html", "text/html; charset=utf-8"),
        )
        .route(
            "/auth-return.js",
            static_asset!("auth-return.js", "text/javascript; charset=utf-8"),
        )
        .route("/api/config", get(config).post(set_config))
        .route("/api/scan", post(scan))
        .route("/api/thumbnail", post(thumbnail))
        .route("/api/output", post(output))
        .route("/api/jobs", get(jobs).post(submit))
        .route("/api/jobs/clear", post(clear))
        .route("/api/jobs/clear-abnormal", post(clear_abnormal))
        .route("/api/jobs/cancel", post(cancel_all))
        .route(
            "/api/jobs/pause",
            post(
                |State(app): State<App>, axum::Extension(user): axum::Extension<User>| async move {
                    set_queue_pause(&app, user, true)
                },
            ),
        )
        .route(
            "/api/jobs/resume",
            post(
                |State(app): State<App>, axum::Extension(user): axum::Extension<User>| async move {
                    set_queue_pause(&app, user, false)
                },
            ),
        )
        .route("/api/jobs/{id}/{action}", post(job_action))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(DefaultBodyLimit::max(16 << 20))
        .layer(middleware::from_fn_with_state(app.clone(), authenticate))
        .with_state(app);
    Router::new()
        .nest("/app/video-transcode/", inner)
        .route(
            PREFIX,
            axum::routing::any(|| async { Redirect::temporary("/app/video-transcode/") }),
        )
        .layer(middleware::from_fn(security_headers))
}

async fn config(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
) -> Json<serde_json::Value> {
    Json(json!({"version": env!("CARGO_PKG_VERSION"),
        "engine": app.queue.engine(), "engines": app.queue.engines,
        "videoExtensions": access::VIDEO_EXTENSIONS, "audioExtensions": access::AUDIO_EXTENSIONS,
        "cpuCount": cpu_count(), "admin": user.admin, "local": app.local, "uid": user.uid}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EngineRequest {
    engine: String,
}

async fn set_config(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if !user.admin {
        return error(StatusCode::FORBIDDEN, DENIED);
    }
    let req: EngineRequest = match decode(body) {
        Ok(req) => req,
        Err(err) => return err,
    };
    if !app.queue.engines.get(&req.engine).is_some_and(|e| e.ready) {
        return error(StatusCode::BAD_REQUEST, "所选转码引擎不可用");
    }
    if app.queue.set_engine(req.engine.clone()).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "无法保存引擎设置");
    }
    Json(json!({"engine": req.engine})).into_response()
}

#[derive(Default, Serialize)]
struct ScanProgress {
    found: usize,
    recent: VecDeque<String>,
    checked: Option<usize>,
}

async fn scan_idle(mut activity: watch::Receiver<ScanProgress>) {
    while let Ok(Ok(())) = timeout(Duration::from_secs(120), activity.changed()).await {}
}

#[tokio::test(start_paused = true)]
async fn scan_timeout_restarts_on_discovery_and_probe() {
    let (progress, updates) = watch::channel(ScanProgress::default());
    let idle = scan_idle(updates);
    tokio::pin!(idle);
    let wait = Duration::from_secs(100);
    assert!(timeout(wait, &mut idle).await.is_err());
    progress.send_modify(|p| p.found += 1);
    assert!(timeout(wait, &mut idle).await.is_err());
    progress.send_modify(|p| p.checked = Some(1));
    assert!(timeout(wait, &mut idle).await.is_err());
    assert!(timeout(Duration::from_secs(21), idle).await.is_ok());
}

async fn scan(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let req: Selections = match decode(body) {
        Ok(req) => req,
        Err(err) => return err,
    };
    if req.files.len() + req.folders.len() > MAX_BATCH || req.recursive_folders.len() > MAX_BATCH {
        return error(StatusCode::BAD_REQUEST, "批次文件数量过多");
    }
    let (progress, updates) = watch::channel(ScanProgress::default());
    let activity = progress.subscribe();
    let scan = async move {
        let filter = req.mode == "video" && !req.force_reencode;
        let mut result = app
            .queue
            .access
            .scan(user.uid, req, |path| {
                progress.send_modify(|p| {
                    p.found += 1;
                    if p.recent.len() == 4 {
                        p.recent.pop_front();
                    }
                    p.recent.push_back(path.to_owned());
                });
            })
            .await?;
        if filter {
            (result.already_transcoded, result.unverified) =
                filter_transcoded(&app, &mut result.files, |n| {
                    progress.send_modify(|p| p.checked = Some(n));
                })
                .await?;
        }
        Ok::<_, anyhow::Error>(result)
    };
    let run = async move {
        tokio::select! {
            result = scan => result,
            _ = scan_idle(activity) => bail!("扫描超时：连续 120 秒未找到新文件或完成检查"),
        }
    };
    const NDJSON: &str = "application/x-ndjson";
    if !headers.get("accept").is_some_and(|v| v == NDJSON) {
        return match run.await {
            Ok(result) => Json(result).into_response(),
            Err(err) => rejected(StatusCode::BAD_REQUEST, err),
        };
    }

    // The body owns the scan future: disconnecting drops the walk and its probe JoinSet.
    let throttle = tokio::time::interval(Duration::from_millis(250));
    let stream = futures_util::stream::unfold(
        Some((Box::pin(run), updates, throttle)),
        |state| async move {
            let (mut run, mut updates, mut throttle) = state?;
            let (line, next) = tokio::select! {
                result = &mut run => {
                    let line = match result {
                        Ok(result) => serde_json::to_string(&result).unwrap(),
                        Err(err) => json!({"error": format!("{err:#}")}).to_string(),
                    };
                    (line, None)
                }
                _ = async {
                    throttle.tick().await;
                    let _ = timeout(Duration::from_secs(10), updates.changed()).await;
                } => {
                    let line = serde_json::to_string(&*updates.borrow_and_update()).unwrap();
                    (line, Some((run, updates, throttle)))
                }
            };
            Some((Ok::<_, std::convert::Infallible>(line + "\n"), next))
        },
    );
    (
        [("content-type", NDJSON), ("x-accel-buffering", "no")],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn filter_transcoded(
    app: &App,
    paths: &mut Vec<String>,
    mut checked: impl FnMut(usize),
) -> Result<(usize, usize)> {
    const PARALLEL: usize = 4;
    let mut checks = JoinSet::new();
    let mut entries = std::mem::take(paths).into_iter().enumerate();
    let mut accepted = Vec::new();
    let mut marked = 0;
    let mut unverified = 0;
    let engine = app.queue.engine();
    loop {
        checked(accepted.len() + marked);
        while checks.len() < PARALLEL {
            let Some((index, path)) = entries.next() else {
                break;
            };
            let app = app.clone();
            let engine_id = engine.clone();
            checks.spawn(async move {
                let result = async {
                    let engine = app
                        .queue
                        .engines
                        .get(&engine_id)
                        .filter(|engine| engine.ready)?;
                    let file = access::open_source(&path).ok()?;
                    let key = (engine_id, MediaFileVersion::from(&file.metadata().ok()?));
                    if let Some(&marked) = app.marker_cache.lock().unwrap().get(&key) {
                        return Some(marked);
                    }
                    let _slot = app.preflight.acquire().await.ok()?;
                    let info = engine
                        .probe_until(
                            "balanced",
                            &file,
                            &CancellationToken::new(),
                            Duration::from_secs(5),
                        )
                        .await
                        .ok()?;
                    if MediaFileVersion::from(&file.metadata().ok()?) != key.1 {
                        return None;
                    }
                    let marked = info.already_transcoded();
                    let mut cache = app.marker_cache.lock().unwrap();
                    // shortcut: bulk eviction bounds memory, use incremental eviction if multi-batch churn is common
                    if cache.len() >= MAX_BATCH * 4 {
                        cache.clear();
                    }
                    cache.insert(key, marked);
                    Some(marked)
                }
                .await;
                (index, path, result)
            });
        }
        match checks.join_next().await {
            Some(Ok((_, _, Some(true)))) => marked += 1,
            Some(Ok((index, path, result))) => {
                unverified += usize::from(result.is_none());
                accepted.push((index, path));
            }
            Some(Err(err)) => return Err(err).context("预检媒体文件失败"),
            None => break,
        }
    }
    accepted.sort_unstable_by_key(|(index, _)| *index);
    paths.extend(accepted.into_iter().map(|(_, path)| path));
    Ok((marked, unverified))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThumbnailRequest {
    path: String,
}

async fn thumbnail(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let req: ThumbnailRequest = match decode(body) {
        Ok(req) => req,
        Err(err) => return err,
    };
    let engine = app.queue.engine();
    let Some(engine) = app.queue.engines.get(&engine).filter(|engine| engine.ready) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Ok(Ok(_slot)) = timeout(Duration::from_secs(10), app.thumbnails.acquire()).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let input = match app.queue.access.thumbnail_source(user.uid, &req.path).await {
        Ok(input) => input,
        Err(_) => return error(StatusCode::FORBIDDEN, DENIED),
    };
    match engine.thumbnail(&input).await {
        Ok(image) if !image.is_empty() => ([("content-type", "image/jpeg")], image).into_response(),
        _ => StatusCode::NO_CONTENT.into_response(),
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OutputRequest {
    paths: Vec<String>,
}

async fn output(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let req: OutputRequest = match decode(body) {
        Ok(req) => req,
        Err(err) => return err,
    };
    if req.paths.is_empty() || req.paths.len() > MAX_BATCH {
        return error(StatusCode::BAD_REQUEST, "输出目录数量无效");
    }
    match timeout(
        Duration::from_secs(30),
        app.queue.access.check_output(user.uid, &req.paths),
    )
    .await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(err)) => rejected(StatusCode::FORBIDDEN, err),
        Err(_) => error(StatusCode::FORBIDDEN, "检查输出目录超时"),
    }
}

async fn jobs(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
    headers: HeaderMap,
) -> Response {
    let version = headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    let (etag, jobs, paused) = app.queue.list(user.uid, version);
    let mut headers = HeaderMap::new();
    headers.insert(ETAG, etag.parse().unwrap());
    headers.insert(
        "x-queue-paused",
        if paused { "1" } else { "0" }.parse().unwrap(),
    );
    match jobs {
        Some(jobs) => (headers, Json(jobs)).into_response(),
        None => (StatusCode::NOT_MODIFIED, headers).into_response(),
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SubmitRequest {
    inputs: Vec<String>,
    settings: Settings,
    #[serde(rename = "forceReencode")]
    force_reencode: bool,
}

async fn submit(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let mut req: SubmitRequest = match decode(body) {
        Ok(req) => req,
        Err(err) => return err,
    };
    if let Err(err) = req.settings.validate() {
        return rejected(StatusCode::BAD_REQUEST, err);
    }
    if req.inputs.is_empty() || req.inputs.len() > MAX_BATCH {
        return error(
            StatusCode::BAD_REQUEST,
            format!("请选择 1 至 {MAX_BATCH} 个媒体文件"),
        );
    }
    req.inputs.sort_unstable();
    req.inputs.dedup();
    let force_reencode = req.settings.mode == "video" && req.force_reencode;
    let check = async {
        let access = &app.queue.access;
        match access
            .require_inputs(user.uid, &req.inputs, &req.settings.mode)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "所选文件无法读取，或格式不受支持",
                ));
            }
            Err(err) => return Err(rejected(StatusCode::FORBIDDEN, err)),
        }
        let (marked, unverified) = if req.settings.mode == "video" && !force_reencode {
            filter_transcoded(&app, &mut req.inputs, |_| {})
                .await
                .map_err(|err| rejected(StatusCode::SERVICE_UNAVAILABLE, err))?
        } else {
            (0, 0)
        };
        let mut dirs: Vec<_> = req
            .inputs
            .iter()
            .map(|input| directory(input, &req.settings).to_owned())
            .collect();
        dirs.sort_unstable();
        dirs.dedup();
        if !dirs.is_empty() {
            access
                .check_output(user.uid, &dirs)
                .await
                .map_err(|err| rejected(StatusCode::FORBIDDEN, err))?;
        }
        Ok((marked, unverified))
    };
    let (marked, unverified) = match timeout(Duration::from_secs(120), check).await {
        Ok(Ok(counts)) => counts,
        Ok(Err(err)) => return err,
        Err(_) => return error(StatusCode::BAD_REQUEST, "检查素材超时"),
    };
    if req.inputs.is_empty() {
        return Json(json!({"added": 0, "alreadyTranscoded": marked, "unverified": unverified}))
            .into_response();
    }
    match app
        .queue
        .add(user.uid, req.inputs, req.settings, force_reencode)
    {
        Ok(added) => (
            StatusCode::CREATED,
            Json(json!({"added": added, "alreadyTranscoded": marked, "unverified": unverified})),
        )
            .into_response(),
        Err(err) => rejected(StatusCode::SERVICE_UNAVAILABLE, err),
    }
}

async fn clear(State(app): State<App>, axum::Extension(user): axum::Extension<User>) -> Response {
    action(&app, user, "", "clear")
}

async fn clear_abnormal(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
) -> Response {
    action(&app, user, "", "clear-abnormal")
}

async fn cancel_all(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
) -> Response {
    match app.queue.cancel_all(user.uid) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => rejected(StatusCode::CONFLICT, err),
    }
}

fn set_queue_pause(app: &App, user: User, paused: bool) -> Response {
    match app.queue.set_paused(user.uid, paused) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => rejected(StatusCode::CONFLICT, err),
    }
}

async fn job_action(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<User>,
    RoutePath((id, name)): RoutePath<(String, String)>,
) -> Response {
    action(&app, user, &id, &name)
}

fn action(app: &App, user: User, id: &str, name: &str) -> Response {
    match app.queue.action(user.uid, id, name) {
        Ok(Some(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "任务不存在"),
        Err(err) => rejected(StatusCode::CONFLICT, err),
    }
}

#[derive(Default)]
struct Args {
    data: String,
    socket: String,
    bundled: String,
    dev_root: String,
    dev_listen: String,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut parsed = Self {
            dev_listen: "127.0.0.1:19160".into(),
            ..Self::default()
        };
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            let (key, value) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(key, value)| (key, Some(value)));
            let dst = match key.trim_start_matches('-') {
                "data" => &mut parsed.data,
                "socket" => &mut parsed.socket,
                "bundled" => &mut parsed.bundled,
                "dev-root" => &mut parsed.dev_root,
                "dev-listen" => &mut parsed.dev_listen,
                _ => bail!("未知参数 {key}"),
            };
            *dst = value
                .map(str::to_owned)
                .or_else(|| args.next())
                .with_context(|| format!("缺少参数 {key} 的值"))?;
        }
        ensure!(!parsed.data.is_empty(), "请指定 -data");
        Ok(parsed)
    }
}

async fn start(args: Args) -> Result<()> {
    let local = !args.dev_root.is_empty();
    let token = env::var("TRIM_API_TOKEN").unwrap_or_default();
    ensure!(
        local || (!args.socket.is_empty() && !token.is_empty() && unsafe { libc::geteuid() } != 0),
        "飞牛运行模式需要网关 socket、API token 和专用包用户"
    );
    let mut root = None;
    let mut dev_addr = None;
    if local {
        let media = fs::canonicalize(&args.dev_root)?;
        root = Some(media.to_str().context("本地目录名称必须为 UTF-8")?.into());
        let addr: SocketAddr = args.dev_listen.parse().context("开发模式仅支持回环地址")?;
        ensure!(addr.ip().is_loopback(), "开发模式仅支持回环地址");
        dev_addr = Some(addr);
    }
    let data = PathBuf::from(args.data);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data.join("service.lock"))?;
    ensure!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "转码服务正在运行"
    );
    let mut engines = BTreeMap::new();
    let preferred = if args.bundled.is_empty() {
        "system"
    } else {
        engines.insert(
            "bundled".into(),
            inspect_dir(Path::new(&args.bundled)).await,
        );
        "bundled"
    };
    let mut system = system_engine(engines.get("bundled")).await;
    if local && !system.ready {
        system = inspect_dir(Path::new("/usr/bin")).await;
    }
    engines.insert("system".into(), system);
    let access = Access::new(
        Path::new("/var/run/trim_open_gateway_apiscope.socket"),
        token,
        root,
    )?;
    let queue = Arc::new(Queue::open(data, access, engines, preferred)?);
    let router = routes(App {
        queue: queue.clone(),
        thumbnails: Arc::new(Semaphore::new(2)),
        preflight: Arc::new(Semaphore::new(4)),
        marker_cache: Arc::default(),
        local,
    });
    let stop = CancellationToken::new();
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let shutdown = stop.clone().cancelled_owned();
    let mut server = if args.socket.is_empty() {
        let server = axum::serve(
            TcpListener::bind(dev_addr.context("缺少监听地址")?).await?,
            router,
        );
        tokio::spawn(async move { server.with_graceful_shutdown(shutdown).await })
    } else {
        let path = PathBuf::from(args.socket);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => bail!("网关 socket 路径已被占用"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let mask = unsafe { libc::umask(0o177) };
        let listener = UnixListener::bind(&path);
        unsafe { libc::umask(mask) };
        let listener = listener?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        if !local {
            unsafe { libc::umask(0o022) };
        }
        tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await
        })
    };
    let worker = tokio::spawn(queue.worker(stop.clone()));
    let result = tokio::select! {
        result = &mut server => Some(result),
        _ = term.recv() => None,
        _ = interrupt.recv() => None,
    };
    stop.cancel();
    worker.await?;
    if let Some(result) = result {
        result??;
    } else if timeout(Duration::from_secs(3), &mut server).await.is_err() {
        server.abort();
    }
    Ok(())
}

use std::os::unix::fs::DirBuilderExt;

#[tokio::main]
async fn main() -> Result<()> {
    start(Args::parse()?).await
}
