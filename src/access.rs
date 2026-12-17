use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, CString},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
    time::Duration,
};

pub const DENIED: &str = "路径未授权，或当前用户没有所需的读写权限";
const SOURCE_MISSING: &str =
    "源文件不存在，可能已被移动或删除。请检查原路径或确认输出目录中是否已有转码成品";
pub const MAX_BATCH: usize = 10_000;
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "mov", "avi", "webm", "m4v", "ts", "mts", "m2ts", "mpg", "mpeg", "wmv", "flv",
    "3gp", "ogv", "vob", "asf",
];
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "aac", "m4a", "mp3", "flac", "opus", "ogg", "oga", "wav", "aif", "aiff", "wma", "ac3", "eac3",
    "mka", "alac", "mp2",
];
const LEGACY_PREFIX: &str = ".fnos-transcode-";
const ACL_BATCH: usize = 128;

pub struct Access {
    client: reqwest::Client,
    token: String,
    root: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Acl {
    #[serde(alias = "Path")]
    path: String,
    #[serde(alias = "Readable")]
    readable: bool,
    #[serde(alias = "Writable")]
    writable: bool,
    #[serde(alias = "Deletable")]
    deletable: bool,
}

#[derive(Default, Deserialize)]
struct Grants {
    #[serde(alias = "Paths")]
    paths: Option<Vec<String>>,
}

impl Access {
    pub fn new(socket: &Path, token: String, root: Option<String>) -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .unix_socket(socket.to_owned())
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
            token,
            root,
        })
    }

    async fn call<T: DeserializeOwned + Default>(&self, req: &str, data: Value) -> Result<T> {
        let mut response = self
            .client
            .post("http://localhost/api/v1/trimapp")
            .bearer_auth(&self.token)
            .json(&json!({"appName": "video-transcode", "req": req, "data": data}))
            .send()
            .await
            .context("飞牛权限服务不可用")?;
        let invalid = "飞牛权限服务未返回有效授权结果";
        ensure!(response.status() == 200, "{invalid}");
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.context(invalid)? {
            ensure!(body.len() + chunk.len() <= 4 << 20, "{invalid}");
            body.extend_from_slice(&chunk);
        }
        #[derive(Deserialize)]
        struct Reply {
            #[serde(alias = "Code")]
            code: i64,
            #[serde(alias = "Data")]
            data: Value,
        }
        let reply: Reply = serde_json::from_slice(&body).context(invalid)?;
        ensure!(reply.code == 0, "{invalid}");
        Ok(serde_json::from_value::<Option<T>>(reply.data)
            .context(invalid)?
            .unwrap_or_default())
    }

    pub fn valid(&self, path: &str) -> bool {
        if !path.starts_with('/')
            || path.contains('\0')
            || (path != "/"
                && path[1..]
                    .split('/')
                    .any(|part| matches!(part, "" | "." | "..")))
        {
            return false;
        }
        if let Some(root) = &self.root {
            return within(root, path);
        }
        path[1..]
            .split('/')
            .next()
            .and_then(|volume| volume.strip_prefix("vol"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }

    async fn permissions(&self, uid: u32, paths: &[String]) -> Result<HashMap<String, Acl>> {
        ensure!(paths.iter().all(|p| self.valid(p)), "{DENIED}");
        let mut acl = HashMap::with_capacity(paths.len());
        if self.root.is_some() {
            for path in paths {
                acl.insert(
                    path.clone(),
                    Acl {
                        path: path.clone(),
                        readable: true,
                        writable: true,
                        deletable: true,
                    },
                );
            }
        } else {
            for chunk in paths.chunks(ACL_BATCH) {
                let entries: Vec<Acl> = self
                    .call("trim.file.checkUserACL", json!({"uid": uid, "path": chunk}))
                    .await?;
                acl.extend(entries.into_iter().map(|entry| (entry.path.clone(), entry)));
            }
        }
        Ok(acl)
    }

    async fn grants(&self, uid: u32) -> Result<Vec<String>> {
        if let Some(root) = &self.root {
            return Ok(vec![root.clone()]);
        }
        let personal: Grants = self
            .call("trim.file.getUserAccessibleFolders", json!({"uid": uid}))
            .await?;
        let shared: Grants = self
            .call("trim.file.getSharedAccessibleFolders", json!({}))
            .await?;
        let mut paths = personal.paths.unwrap_or_default();
        paths.extend(shared.paths.unwrap_or_default());
        for path in &mut paths {
            path.truncate(path.trim_end_matches('/').len());
        }
        paths.retain(|path| self.valid(path));
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }

    pub async fn require_inputs(&self, uid: u32, paths: &[String], mode: &str) -> Result<bool> {
        let grants = self.grants(uid).await?;
        let acl = self.permissions(uid, paths).await?;
        Ok(paths
            .iter()
            .all(|p| readable(&acl, p) && granted(&grants, p) && media_file(p, mode)))
    }

    pub async fn require_source(&self, uid: u32, path: &str) -> Result<()> {
        let grants = self.grants(uid).await?;
        let acl = self.permissions(uid, &[path.into()]).await?;
        ensure!(readable(&acl, path) && granted(&grants, path), "{DENIED}");
        Ok(())
    }

    pub async fn thumbnail_source(&self, uid: u32, path: &str) -> Result<File> {
        ensure!(media_file(path, "video"), "{DENIED}");
        self.require_source(uid, path).await?;
        open_source(path)
    }

    pub async fn check_job(&self, uid: u32, input: &str, output: Option<&str>) -> Result<()> {
        let grants = self.grants(uid).await?;
        let mut paths = vec![input.to_owned()];
        if let Some(output) = output {
            paths.push(output.to_owned());
        }
        let acl = self.permissions(uid, &paths).await?;
        ensure!(granted(&grants, input), "{DENIED} {input}");
        if !readable(&acl, input) {
            // A missing file can also have no readable ACL. Only check inside a readable grant.
            if let Some(parent) = Path::new(input).parent().and_then(Path::to_str)
                && granted(&grants, parent)
                && readable(&self.permissions(uid, &[parent.into()]).await?, parent)
                && open_path(input, libc::O_PATH)
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                anyhow::bail!("{SOURCE_MISSING}");
            }
            anyhow::bail!("{DENIED} {input}");
        }
        if let Some(output) = output {
            require_output(&grants, &acl, output)?;
        }
        Ok(())
    }

    pub async fn check_source_delete(&self, uid: u32, input: &str, parent: &str) -> Result<()> {
        let grants = self.grants(uid).await?;
        let acl = self.permissions(uid, &[input.into()]).await?;
        ensure!(
            granted(&grants, input)
                && granted(&grants, parent)
                && acl.get(input).is_some_and(|access| access.deletable),
            "当前账号缺少原片的删除权限"
        );
        ensure!(writable(parent), "应用无法写入源目录");
        Ok(())
    }

    pub async fn check_output(&self, uid: u32, paths: &[String]) -> Result<()> {
        let grants = self.grants(uid).await?;
        let acl = self.permissions(uid, paths).await?;
        for path in paths {
            require_output(&grants, &acl, path)?;
        }
        Ok(())
    }

    pub async fn scan(
        &self,
        uid: u32,
        req: Selections,
        mut found: impl FnMut(&str),
    ) -> Result<ScanResult> {
        ensure!(
            matches!(req.mode.as_str(), "video" | "audio"),
            "请选择视频或纯音频模式"
        );
        let mut result = ScanResult::default();
        let grants = self.grants(uid).await?;
        if !req.folders.is_empty() {
            let acl = self.permissions(uid, &req.folders).await?;
            for path in &req.folders {
                ensure!(readable(&acl, path), "{DENIED}");
                ensure!(granted(&grants, path), "请先通过飞牛选择器授权该目录");
            }
        }
        let recursive_folders: HashSet<_> = req.recursive_folders.into_iter().collect();
        let mut pending: Vec<_> = req
            .folders
            .into_iter()
            .map(|path| {
                let recursive = req.recursive || recursive_folders.contains(&path);
                (path, recursive)
            })
            .collect();
        // Visit overlapping recursive selections before shallow selections.
        pending.sort_by_key(|(_, recursive)| *recursive);
        let mut candidates = HashSet::new();
        let mut add = async |path: String| -> Result<()> {
            if candidates.insert(path.clone()) {
                ensure!(
                    candidates.len() <= MAX_BATCH,
                    "每批最多添加 {MAX_BATCH} 个文件，请选择较小的目录范围"
                );
                let readable =
                    tokio::task::spawn_blocking(move || open_source(&path).is_ok().then_some(path))
                        .await?;
                if let Some(path) = readable {
                    found(&path);
                    result.files.push(path);
                }
            }
            Ok(())
        };
        let mut visited = HashSet::new();
        while let Some((path, recursive)) = pending.pop() {
            if !visited.insert(path.clone()) {
                continue;
            }
            let root = path.clone();
            let dir = tokio::task::spawn_blocking(move || {
                open_path(&root, libc::O_RDONLY | libc::O_DIRECTORY)
            })
            .await??;
            let mut entries = tokio::fs::read_dir(fd_path(&dir)).await?;
            let mut has_subfolders = false;
            let mut has_media = false;
            let mut exhausted = false;
            while !exhausted {
                let mut names = Vec::new();
                let mut directories = Vec::new();
                for _ in 0..ACL_BATCH {
                    let Some(entry) = entries.next_entry().await? else {
                        exhausted = true;
                        break;
                    };
                    let Ok(name) = entry.file_name().into_string() else {
                        continue;
                    };
                    if name.starts_with(LEGACY_PREFIX) {
                        continue;
                    }
                    let kind = entry.file_type().await?;
                    if kind.is_dir() {
                        has_subfolders = true;
                        if !recursive {
                            continue;
                        }
                    } else if kind.is_file() && media_file(&name, &req.mode) {
                        has_media = true;
                    } else {
                        continue;
                    }
                    names.push(format!("{}/{name}", path.trim_end_matches('/')));
                    directories.push(kind.is_dir());
                }
                let acl = self.permissions(uid, &names).await?;
                for (name, directory) in names.into_iter().zip(directories) {
                    if !readable(&acl, &name) {
                        result.skipped += 1;
                    } else if directory {
                        pending.push((name, true));
                    } else {
                        add(name).await?;
                    }
                }
            }
            if !recursive && has_subfolders && !has_media {
                result.shallow_empty_folders.push(path);
            }
        }
        for chunk in req.files.chunks(ACL_BATCH) {
            let acl = self.permissions(uid, chunk).await?;
            for path in chunk {
                if !readable(&acl, path) || !media_file(path, &req.mode) {
                    result.skipped += 1;
                } else if granted(&grants, path) {
                    add(path.clone()).await?;
                } else if let Some(parent) = Path::new(path)
                    .parent()
                    .and_then(Path::to_str)
                    .filter(|parent| self.valid(parent))
                {
                    result.ungranted_folders.push(parent.into());
                } else {
                    result.skipped += 1;
                }
            }
        }
        result.ungranted_folders.sort_unstable();
        result.ungranted_folders.dedup();
        result.skipped += candidates.len() - result.files.len();
        result.files.sort_unstable();
        Ok(result)
    }
}

fn within(root: &str, path: &str) -> bool {
    path == root
        || path
            .strip_prefix(root.trim_end_matches('/'))
            .is_some_and(|s| s.starts_with('/'))
}

fn readable(acl: &HashMap<String, Acl>, path: &str) -> bool {
    acl.get(path).is_some_and(|a| a.readable)
}

fn granted(grants: &[String], path: &str) -> bool {
    grants.iter().any(|root| within(root, path))
}

fn require_output(grants: &[String], acl: &HashMap<String, Acl>, path: &str) -> Result<()> {
    ensure!(
        granted(grants, path),
        "请先授权输出目录 {path}，或改选其他目录"
    );
    ensure!(
        acl.get(path).is_some_and(|a| a.writable) && writable(path),
        "当前无法写入输出目录 {path}，请检查写入权限或改选其他目录"
    );
    Ok(())
}

fn writable(path: &str) -> bool {
    let Ok(dir) = open_path(path, libc::O_PATH | libc::O_DIRECTORY) else {
        return false;
    };
    unsafe {
        libc::faccessat(
            dir.as_raw_fd(),
            c".".as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        ) == 0
    }
}

pub fn fd_path(fd: &File) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

pub fn open_path(path: &str, flags: i32) -> io::Result<File> {
    let mut parts = Path::new(path).components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // OpenOptions masks O_ACCMODE, which includes O_PATH on musl.
    let open = |parent, name: &CStr, flags| {
        let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    };
    let mut dir = open(
        libc::AT_FDCWD,
        c"/",
        if parts.peek().is_none() {
            flags
        } else {
            libc::O_PATH | libc::O_DIRECTORY
        },
    )?;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let mode = if parts.peek().is_none() {
            flags
        } else {
            libc::O_PATH | libc::O_DIRECTORY
        };
        let name = CString::new(name.as_bytes())?;
        let next = open(dir.as_raw_fd(), &name, mode)?;
        if next.metadata()?.is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        dir = next;
    }
    Ok(dir)
}

pub fn open_source(path: &str) -> Result<File> {
    let file = match open_path(path, libc::O_RDONLY) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => anyhow::bail!("{SOURCE_MISSING}"),
        result => result?,
    };
    ensure!(file.metadata()?.is_file(), "输入必须是可读取的普通文件");
    Ok(file)
}

pub fn media_file(path: &str, mode: &str) -> bool {
    let Some(name) = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase)
    else {
        return false;
    };
    if name.ends_with(".d.ts") || name.ends_with(".d.mts") {
        return false;
    }
    let Some(ext) = Path::new(&name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    VIDEO_EXTENSIONS.contains(&ext) || mode == "audio" && AUDIO_EXTENSIONS.contains(&ext)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Selections {
    pub files: Vec<String>,
    pub folders: Vec<String>,
    pub recursive_folders: Vec<String>,
    recursive: bool,
    pub mode: String,
    #[serde(rename = "forceReencode")]
    pub force_reencode: bool,
}

#[derive(Default, Serialize)]
pub struct ScanResult {
    pub files: Vec<String>,
    #[serde(rename = "shallowEmptyFolders", skip_serializing_if = "Vec::is_empty")]
    shallow_empty_folders: Vec<String>,
    skipped: usize,
    #[serde(rename = "ungrantedFolders")]
    ungranted_folders: Vec<String>,
    #[serde(rename = "alreadyTranscoded")]
    pub already_transcoded: usize,
    pub unverified: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use std::fs;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn open_path_preserves_path_only_access() {
        let directory = open_path("/", libc::O_PATH | libc::O_DIRECTORY).unwrap();
        let flags = unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0 && flags & libc::O_PATH != 0);
    }

    #[tokio::test]
    async fn unix_gateway_grants_revocation_and_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("permissions.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let personal = "/vol1/1000/媒体";
        let external = "/vol00/外接盘";
        let revoked = Arc::new(AtomicBool::new(false));
        let revoked_for_server = revoked.clone();
        let handler = Router::new().route(
            "/api/v1/trimapp",
            post(move |headers: HeaderMap, Json(request): Json<Value>| {
                let revoked = revoked_for_server.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer test-token");
                    assert_eq!(request["appName"], "video-transcode");
                    let data = &request["data"];
                    let uid = data["uid"].as_u64().unwrap_or_default();
                    let reply =
                        match request["req"].as_str().unwrap() {
                            "trim.file.getUserAccessibleFolders" if uid == 1000 => {
                                json!({"paths":[format!("{personal}/"), "/vol9/", "/etc"]})
                            }
                            "trim.file.getUserAccessibleFolders" => json!({"paths":[]}),
                            "trim.file.getSharedAccessibleFolders" => json!({"Paths":[external]}),
                            "trim.file.checkUserACL" => {
                                let acl: Vec<_> = data["path"].as_array().unwrap().iter().map(|p| {
                            let path = p.as_str().unwrap();
                            json!({
                                "Path":p,
                                "Readable":uid == 1000 && !path.ends_with("/missing.mp4") && !revoked.load(Ordering::Relaxed),
                                "Writable":path.ends_with("/sample.mp4"),
                                "deletable":path.ends_with("/deletable.mp4"),
                            })
                        }).collect();
                                json!(acl)
                            }
                            req => panic!("unexpected request {req}"),
                        };
                    Json(json!({"code":0, "data":reply}))
                }
            }),
        );
        let gateway = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
        let access = Access::new(&socket, "test-token".into(), None).unwrap();
        assert_eq!(
            access.grants(1000).await.unwrap(),
            [external, personal, "/vol9"]
        );
        assert_eq!(access.grants(1001).await.unwrap(), [external]);
        let selected_folder = |path: &str| Selections {
            folders: vec![path.into()],
            mode: "video".into(),
            ..Selections::default()
        };
        assert!(
            access
                .scan(1001, selected_folder(personal), |_| {})
                .await
                .is_err()
        );
        assert!(
            access
                .scan(1000, selected_folder(&format!("{personal}-other")), |_| {})
                .await
                .is_err()
        );
        let source = format!("{personal}/sample.mp4");
        let missing = format!("{personal}/missing.mp4");
        for output in [None, Some(personal)] {
            assert_eq!(
                access
                    .check_job(1000, &missing, output)
                    .await
                    .unwrap_err()
                    .to_string(),
                SOURCE_MISSING
            );
        }
        let ungranted = format!("{personal}-other/sample.mp4");
        assert!(access.require_source(1000, &source).await.is_ok());
        assert_eq!(
            access
                .check_source_delete(1000, &source, personal)
                .await
                .unwrap_err()
                .to_string(),
            "当前账号缺少原片的删除权限"
        );
        assert_eq!(
            access
                .check_source_delete(1000, &format!("{personal}/deletable.mp4"), personal)
                .await
                .unwrap_err()
                .to_string(),
            "应用无法写入源目录"
        );
        assert!(access.require_source(1001, &source).await.is_err());
        assert!(access.require_source(1000, &ungranted).await.is_err());
        assert!(
            !access
                .require_inputs(1000, &[source.clone(), ungranted], "video")
                .await
                .unwrap()
        );
        let files = vec![
            format!("{personal}-other/first.mp4"),
            format!("{personal}-other/second.mp4"),
            format!("{personal}-other/notes.txt"),
        ];
        let selections = || Selections {
            files: files.clone(),
            mode: "video".into(),
            ..Selections::default()
        };
        let pending = access.scan(1000, selections(), |_| {}).await.unwrap();
        assert!(pending.files.is_empty());
        assert_eq!(pending.ungranted_folders, [format!("{personal}-other")]);
        assert_eq!(pending.skipped, 1);
        let denied = access.scan(1001, selections(), |_| {}).await.unwrap();
        assert!(denied.ungranted_folders.is_empty());
        assert_eq!(denied.skipped, files.len());
        assert!(
            access
                .check_output(1000, &[external.into()])
                .await
                .unwrap_err()
                .to_string()
                .contains("无法写入")
        );
        revoked.store(true, Ordering::Relaxed);
        assert!(access.require_source(1000, &source).await.is_err());
        assert_eq!(
            access
                .check_job(1000, &missing, None)
                .await
                .unwrap_err()
                .to_string(),
            format!("{DENIED} {missing}")
        );
        gateway.abort();
    }

    #[tokio::test]
    async fn mixed_scan_limits_unique_media() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("videos");
        fs::create_dir(&folder).unwrap();
        for index in 0..MAX_BATCH {
            File::create(folder.join(format!("{index}.mp4"))).unwrap();
        }
        let extra = root.path().join("extra.mp4");
        File::create(&extra).unwrap();
        let access = Access::new(
            &root.path().join("unused.sock"),
            String::new(),
            Some(root.path().to_str().unwrap().into()),
        )
        .unwrap();
        let selections = |file: &Path| Selections {
            files: vec![file.to_str().unwrap().into()],
            folders: vec![folder.to_str().unwrap().into()],
            mode: "video".into(),
            ..Selections::default()
        };
        let mut found = 0;
        let result = access
            .scan(1000, selections(&folder.join("0.mp4")), |_| found += 1)
            .await
            .unwrap();
        assert_eq!(result.files.len(), MAX_BATCH);
        assert_eq!(found, MAX_BATCH);
        assert!(access.scan(1000, selections(&extra), |_| {}).await.is_err());
    }
}
