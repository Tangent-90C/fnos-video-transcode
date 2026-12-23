use reqwest::{Client, Response};
use serde_json::{Value, json};
use std::{
    fs,
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::{Instant, sleep};

const APP: &str = "/app/video-transcode";

struct Service {
    child: tokio::process::Child,
    client: Client,
    url: String,
}

impl Service {
    async fn start(media: &Path, data: &Path) -> Self {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let binary = std::env::var_os("FNOS_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_video-transcode").into());
        let mut command = tokio::process::Command::new(binary);
        command
            .args([
                "-dev-root",
                media.to_str().unwrap(),
                "-data",
                data.to_str().unwrap(),
                "-dev-listen",
                &addr.to_string(),
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if let Some(bundled) = std::env::var_os("FNOS_TEST_BUNDLED") {
            command.arg("-bundled").arg(bundled);
        }
        let mut service = Self {
            child: command.spawn().unwrap(),
            client: Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            url: format!("http://{addr}{APP}"),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(res) = service
                .client
                .get(format!("{}/api/config", service.url))
                .send()
                .await
            {
                assert!(res.status().is_success(), "config status: {}", res.status());
                return service;
            }
            assert!(
                service.child.try_wait().unwrap().is_none(),
                "service exited"
            );
            assert!(Instant::now() < deadline, "service startup timed out");
            sleep(Duration::from_millis(30)).await;
        }
    }

    async fn request(&self, uid: u32, route: &str, body: Option<Value>) -> Response {
        let url = format!("{}/api/{route}", self.url);
        let request = match body {
            Some(body) => self
                .client
                .post(url)
                .json(&body)
                .header("X-Transcode-Request", "1"),
            None => self.client.get(url),
        };
        request
            .header("X-Trim-Userid", uid)
            .header("X-Trim-Isadmin", if uid == 1000 { "true" } else { "false" })
            .send()
            .await
            .unwrap()
    }

    async fn submit(
        &self,
        uid: u32,
        path: &Path,
        codec: &str,
        container: &str,
        audio: &str,
        cpu: &str,
    ) {
        let mode = if codec.is_empty() { "audio" } else { "video" };
        let response = self
            .request(
                uid,
                "jobs",
                Some(json!({"inputs":[path], "settings":{
                    "mode":mode, "codec":codec, "container":container, "audio":audio, "cpu":cpu,
                    "output":"", "quality":"standard", "resolution":0
                }})),
            )
            .await;
        let status = response.status();
        assert_eq!(status, 201, "{}", response.text().await.unwrap());
    }

    async fn jobs(&self, uid: u32) -> Vec<Value> {
        self.request(uid, "jobs", None).await.json().await.unwrap()
    }

    async fn wait(&self, uid: u32, condition: impl Fn(&Vec<Value>) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let jobs = self.jobs(uid).await;
            if condition(&jobs) {
                return jobs;
            }
            assert!(Instant::now() < deadline, "timed out: {jobs:#?}");
            sleep(Duration::from_millis(35)).await;
        }
    }
}

fn ffmpeg(path: &Path, duration: &str, video: &str, audio: &str) {
    let encoder_options: &[&str] = match video {
        "libx265" => &["-x265-params", "pools=1:log-level=error"],
        "libaom-av1" => &["-cpu-used", "8"],
        _ => &[],
    };
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=256x144:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            duration,
            "-c:v",
            video,
            "-threads:v",
            "1",
            "-c:a",
            audio,
        ])
        .args(encoder_options)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn verify_streams(job: &Value, expected: &[&str]) {
    assert_eq!(job["status"], "done", "{job}");
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "json",
            job["result"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let result: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let codecs: Vec<_> = result["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stream| stream["codec_name"].as_str().unwrap())
        .collect();
    assert_eq!(codecs, expected);
}

fn no_staging_dirs(media: &Path) {
    assert!(fs::read_dir(media).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        let name = name.to_string_lossy();
        !name.starts_with(".fnos-transcode-") && !name.ends_with(".part")
    }));
}

#[tokio::test]
async fn missing_queued_source_is_not_a_permission_error() {
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let source = media.path().join("录像.mp4");
    let target = media.path().join("录像_hevc.mp4");
    ffmpeg(&source, "1", "mpeg4", "aac");
    let service = Service::start(media.path(), data.path()).await;
    let action = |route| service.request(1000, route, Some(json!({})));
    assert_eq!(action("jobs/pause").await.status(), 204);
    service
        .submit(1000, &source, "hevc", "source", "copy", "balanced")
        .await;
    fs::rename(&source, &target).unwrap();
    let original = fs::read(&target).unwrap();
    assert_eq!(action("jobs/resume").await.status(), 204);
    let jobs = service
        .wait(1000, |jobs| jobs[0]["status"] == "failed")
        .await;
    let error = jobs[0]["error"].as_str().unwrap();
    assert!(
        error.contains("源文件不存在") && !error.contains("权限"),
        "{error}"
    );
    assert!(jobs[0].get("result").is_none());
    assert_eq!(fs::read(target).unwrap(), original);
    assert_eq!(action("jobs/clear-abnormal").await.status(), 204);
    assert!(service.jobs(1000).await.is_empty());
}

#[tokio::test]
async fn removes_source_only_after_successful_opt_in() {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        return;
    }
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let export = media.path().join("导出");
    fs::create_dir(&export).unwrap();
    let kept = media.path().join("保留.mp4");
    let deleted = media.path().join("删除.mp4");
    let broken = media.path().join("损坏.mp4");
    ffmpeg(&kept, "1", "mpeg4", "aac");
    fs::copy(&kept, &deleted).unwrap();
    fs::write(&broken, b"invalid mp4").unwrap();
    let with_subtitles = media.path().join("带字幕.mkv");
    let with_chapters = media.path().join("带章节.mkv");
    let subtitle = media.path().join("subtitle.srt");
    let chapters = media.path().join("chapters.ffmeta");
    fs::write(&subtitle, b"1\n00:00:00,000 --> 00:00:01,000\nSubtitle\n").unwrap();
    fs::write(
        &chapters,
        b";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1000\ntitle=Chapter\n",
    )
    .unwrap();
    for (metadata, mapping, dest) in [
        (&subtitle, ["-map", "1:0"], &with_subtitles),
        (&chapters, ["-map_chapters", "1"], &with_chapters),
    ] {
        let output = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&kept)
            .arg("-i")
            .arg(metadata)
            .args(["-map", "0"])
            .args(mapping)
            .args(["-c", "copy"])
            .arg(dest)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let service = Service::start(media.path(), data.path()).await;
    service
        .submit(1000, &kept, "hevc", "mp4", "copy", "balanced")
        .await;
    let mut settings = json!({"mode":"video", "codec":"hevc", "container":"mp4",
        "audio":"copy", "cpu":"balanced", "quality":"standard", "resolution":0,
        "output":export, "deleteSource":true});
    let response = service
        .request(
            1000,
            "jobs",
            Some(json!({
                "inputs":[deleted, broken, with_subtitles, with_chapters], "settings": settings
            })),
        )
        .await;
    assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    let jobs = service
        .wait(1000, |jobs| {
            jobs.len() == 5
                && jobs
                    .iter()
                    .all(|job| matches!(job["status"].as_str(), Some("done" | "failed")))
        })
        .await;
    let job_for = |path: &Path| {
        jobs.iter()
            .find(|job| job["input"] == path.to_str().unwrap())
            .unwrap()
    };
    verify_streams(job_for(&kept), &["hevc", "aac"]);
    assert!(kept.is_file());
    let done = job_for(&deleted);
    verify_streams(done, &["hevc", "aac"]);
    assert_eq!(done["sourceDeleted"], true);
    assert!(!deleted.exists());
    assert_eq!(
        Path::new(done["result"].as_str().unwrap()).parent(),
        Some(export.as_path())
    );
    assert_eq!(job_for(&broken)["status"], "failed");
    assert!(broken.is_file());
    for original in [&with_subtitles, &with_chapters] {
        let protected = job_for(original);
        verify_streams(protected, &["hevc", "aac"]);
        assert!(protected["error"].as_str().unwrap().contains("轨道或章节"));
        assert!(original.is_file());
    }

    let response = service
        .request(
            1000,
            "jobs",
            Some(json!({
                "inputs":[done["result"]], "settings": settings
            })),
        )
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["alreadyTranscoded"],
        1
    );
    assert!(Path::new(done["result"].as_str().unwrap()).is_file());

    settings["mode"] = json!("audio");
    settings["audio"] = json!("aac");
    let response = service
        .request(
            1000,
            "jobs",
            Some(json!({
                "inputs":[kept], "settings": settings
            })),
        )
        .await;
    assert_eq!(response.status(), 400);
    no_staging_dirs(&export);
}

#[tokio::test]
async fn deletes_recoverable_source_only_when_enabled() {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        return;
    }
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let kept = media.path().join("keep.mp4");
    let deleted = media.path().join("delete.mp4");
    let ordinary = media.path().join("ordinary.mp4");
    ffmpeg(&kept, "2", "libx264", "aac");
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pos,size",
            "-of",
            "json",
        ])
        .arg(&kept)
        .output()
        .unwrap();
    assert!(probe.status.success());
    let packets: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let packet = &packets["packets"][15];
    let pos: usize = packet["pos"].as_str().unwrap().parse().unwrap();
    let size: usize = packet["size"].as_str().unwrap().parse().unwrap();
    let mut source = fs::read(&kept).unwrap();
    // Damage a slice while leaving the MP4 indexes and the other frames intact.
    source[pos + size / 2..pos + size].fill(0);
    fs::write(&kept, &source).unwrap();
    fs::write(&deleted, &source).unwrap();
    fs::write(&ordinary, &source).unwrap();

    let service = Service::start(media.path(), data.path()).await;
    let mut settings = json!({"mode":"video", "codec":"hevc", "container":"mp4",
        "audio":"copy", "cpu":"balanced", "quality":"standard", "deleteSourceAfterRecovery":true});
    let invalid = service
        .request(
            1000,
            "jobs",
            Some(json!({"inputs":[deleted], "settings":settings})),
        )
        .await;
    assert_eq!(invalid.status(), 400);

    settings["deleteSource"] = json!(true);
    for (path, enabled) in [(&kept, false), (&deleted, true)] {
        settings["deleteSourceAfterRecovery"] = json!(enabled);
        let response = service
            .request(
                1000,
                "jobs",
                Some(json!({"inputs":[path], "settings":settings})),
            )
            .await;
        assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
    }
    service
        .submit(1000, &ordinary, "hevc", "mp4", "copy", "balanced")
        .await;
    let jobs = service
        .wait(1000, |jobs| {
            jobs.len() == 3
                && jobs
                    .iter()
                    .all(|job| matches!(job["status"].as_str(), Some("done" | "failed")))
        })
        .await;
    for job in &jobs {
        verify_streams(job, &["hevc", "aac"]);
    }
    assert!(jobs[0]["error"].as_str().unwrap().contains("原片已保留"));
    assert!(kept.is_file());
    assert_eq!(jobs[1]["sourceDeleted"], true);
    assert!(jobs[1]["error"].as_str().unwrap().contains("已容错转码"));
    assert!(!deleted.exists());
    assert!(jobs[2]["error"].as_str().unwrap().contains("解码错误"));
    assert!(ordinary.is_file());
    assert_eq!(
        service
            .request(1000, "jobs/clear", Some(json!({})))
            .await
            .status(),
        204
    );
    assert_eq!(service.jobs(1000).await, jobs);
}

#[tokio::test]
async fn skips_existing_target_and_keeps_distinct_sources_with_the_same_name() {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        return;
    }
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let first_dir = media.path().join("first");
    let second_dir = media.path().join("second");
    let export = media.path().join("export");
    for directory in [&first_dir, &second_dir, &export] {
        fs::create_dir(directory).unwrap();
    }
    let first = first_dir.join("clip.mp4");
    let second = second_dir.join("clip.mp4");
    ffmpeg(&first, "1", "mpeg4", "aac");
    fs::copy(&first, &second).unwrap();
    fs::write(export.join("clip_hevc.mp4.interrupted.part"), b"partial").unwrap();
    let service = Service::start(media.path(), data.path()).await;
    let settings = json!({"mode":"video", "codec":"hevc", "container":"mp4",
        "audio":"copy", "cpu":"balanced", "quality":"standard", "resolution":0,
        "output":export});
    let submit = |input: &Path, settings: &Value, force| {
        json!({
            "inputs":[input], "settings":settings, "forceReencode":force
        })
    };
    let queue = |body| service.request(1000, "jobs", Some(body));
    let wait = |count| {
        service.wait(1000, move |jobs| {
            jobs.len() == count
                && jobs.iter().all(|job| {
                    matches!(job["status"].as_str(), Some("done" | "skipped" | "failed"))
                })
        })
    };

    assert_eq!(queue(submit(&first, &settings, false)).await.status(), 201);
    let jobs = wait(1).await;
    let first_result = jobs[0]["result"].clone();
    verify_streams(&jobs[0], &["hevc", "aac"]);
    assert_eq!(first_result, export.join("clip_hevc.mp4").to_str().unwrap());

    let mut delete = settings.clone();
    delete["deleteSource"] = json!(true);
    assert_eq!(queue(submit(&first, &delete, false)).await.status(), 201);
    let jobs = wait(2).await;
    assert_eq!(jobs[1]["status"], "skipped", "{}", jobs[1]);
    assert_eq!(jobs[1]["result"], first_result);
    assert!(first.is_file());

    assert_eq!(queue(submit(&second, &settings, false)).await.status(), 201);
    let jobs = wait(3).await;
    verify_streams(&jobs[2], &["hevc", "aac"]);
    let second_result = jobs[2]["result"].clone();
    assert_eq!(
        second_result,
        export.join("clip_hevc-2.mp4").to_str().unwrap()
    );

    assert_eq!(
        service
            .request(1000, "jobs/clear", Some(json!({})))
            .await
            .status(),
        204
    );
    assert_eq!(queue(submit(&second, &settings, false)).await.status(), 201);
    let jobs = wait(1).await;
    assert_eq!(jobs[0]["status"], "skipped", "{}", jobs[0]);
    assert_eq!(jobs[0]["result"], second_result);

    let force = format!("jobs/{}/reencode", jobs[0]["id"].as_str().unwrap());
    assert_eq!(
        service
            .request(1000, &force, Some(json!({})))
            .await
            .status(),
        204
    );
    let jobs = wait(1).await;
    verify_streams(&jobs[0], &["hevc", "aac"]);
    assert_eq!(
        jobs[0]["result"],
        export.join("clip_hevc-3.mp4").to_str().unwrap()
    );
    assert!(export.join("clip_hevc.mp4.interrupted.part").is_file());

    // Fast-start MP4 retains its header and source marker after truncation.
    let truncated = Path::new(jobs[0]["result"].as_str().unwrap());
    let size = fs::metadata(truncated).unwrap().len();
    fs::OpenOptions::new()
        .write(true)
        .open(truncated)
        .unwrap()
        .set_len(size / 2)
        .unwrap();
    fs::remove_file(second_result.as_str().unwrap()).unwrap();
    assert_eq!(queue(submit(&second, &settings, false)).await.status(), 201);
    let jobs = wait(2).await;
    verify_streams(&jobs[1], &["hevc", "aac"]);
    assert_ne!(jobs[1]["result"], truncated.to_str().unwrap());

    let healthy = Path::new(jobs[1]["result"].as_str().unwrap());
    fs::remove_file(healthy).unwrap();
    fs::rename(truncated, healthy).unwrap();
    assert_eq!(
        service
            .request(1000, "jobs/clear", Some(json!({})))
            .await
            .status(),
        204,
    );
    assert_eq!(queue(submit(&second, &settings, false)).await.status(), 201);
    let jobs = wait(1).await;
    verify_streams(&jobs[0], &["hevc", "aac"]);
    assert_ne!(jobs[0]["result"], healthy.to_str().unwrap());
}

#[tokio::test]
async fn typescript_declarations_are_not_media() {
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let declaration = media.path().join("index.d.ts");
    let uppercase = media.path().join("INDEX.D.TS");
    let module = media.path().join("types.d.mts");
    let video = media.path().join("录像.ts");
    fs::write(&declaration, "export {};\n").unwrap();
    fs::write(&uppercase, "export {};\n").unwrap();
    fs::write(&module, "export {};\n").unwrap();
    fs::write(&video, "").unwrap();
    let service = Service::start(media.path(), data.path()).await;
    let scanned = service
        .request(
            1000,
            "scan",
            Some(json!({
                "mode":"video", "folders":[media.path()],
                "recursive":true, "forceReencode":true
            })),
        )
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(scanned["files"], json!([video]));
    let rejected = service
        .request(
            1000,
            "jobs",
            Some(json!({
                "inputs":[declaration],
                "settings":{"mode":"video", "codec":"hevc", "container":"source",
                    "audio":"copy", "cpu":"balanced", "quality":"standard",
                    "resolution":0, "output":""}
            })),
        )
        .await;
    assert_eq!(rejected.status(), 400);
    assert!(service.jobs(1000).await.is_empty());
}

#[tokio::test]
async fn scan_progress_and_shallow_folder_hint() {
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let nested = media.path().join("子文件夹");
    let empty = media.path().join("空目录");
    fs::create_dir(&nested).unwrap();
    fs::create_dir(&empty).unwrap();
    for index in 0..256 {
        fs::write(nested.join(format!("影片{index}.mp4")), "").unwrap();
    }
    let service = Service::start(media.path(), data.path()).await;
    let request = json!({
        "mode":"video", "folders":[media.path(), &empty],
        "files":[nested.join("影片0.mp4")], "forceReencode":true
    });
    let shallow = service
        .request(1000, "scan", Some(request))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(shallow["shallowEmptyFolders"], json!([media.path()]));
    assert_eq!(shallow["files"].as_array().unwrap().len(), 1);

    let mut scan = service
        .client
        .post(format!("{}/api/scan", service.url))
        .header("X-Transcode-Request", "1")
        .header("Accept", "application/x-ndjson")
        .json(&json!({"mode":"video", "folders":[media.path()], "recursive":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(scan.headers()["content-type"], "application/x-ndjson");
    let mut first = vec![];
    while !first.contains(&b'\n') {
        first.extend(scan.chunk().await.unwrap().unwrap());
    }
    let progress: Value =
        serde_json::from_slice(first.split(|&c| c == b'\n').next().unwrap()).unwrap();
    assert!(progress["found"].as_u64().unwrap() > 0);
    assert!(
        progress["recent"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| Path::new(p.as_str().unwrap()).starts_with(&nested))
    );
    drop(scan);
}

#[tokio::test]
async fn ffmpeg_queue_and_restart() {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        eprintln!("skipping media integration test: ffmpeg unavailable");
        return;
    }
    let media = match std::env::var_os("FNOS_TEST_MEDIA_ROOT") {
        Some(root) => tempfile::tempdir_in(root).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let media = media.path();
    let data = tempfile::tempdir().unwrap();
    let clip = media.join("样片.mp4");
    let damaged = media.join("待重试.mp4");
    let long = media.join("长视频.mp4");
    let nested = media.join("子文件夹");
    fs::create_dir(&nested).unwrap();
    let nested_clip = nested.join("子目录样片.mp4");
    let unfinished = media.join("长视频_av1.mkv");
    let prior = media.join("样片_hevc.mp4");
    ffmpeg(&clip, "1", "mpeg4", "aac");
    ffmpeg(&long, "30", "mpeg4", "aac");
    ffmpeg(&nested_clip, "1", "mpeg4", "aac");
    fs::write(&prior, "keep").unwrap();
    fs::write(&damaged, "damaged").unwrap();
    let original = fs::read(&clip).unwrap();

    let mut service = Service::start(media, data.path()).await;
    let shallow = service
        .request(
            1000,
            "scan",
            Some(json!({"files":[],"folders":[media],"recursive_folders":[],"mode":"video"})),
        )
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert!(
        !shallow["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == nested_clip.to_str().unwrap())
    );
    let deep = service
        .request(
            1000,
            "scan",
            Some(json!({"files":[],"folders":[media],"recursive_folders":[media],"mode":"video"})),
        )
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert!(
        deep["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == nested_clip.to_str().unwrap())
    );
    let index = service.client.get(&service.url).send().await.unwrap();
    assert_eq!(index.status(), 200);
    assert!(index.text().await.unwrap().contains("添加素材"));
    let conf = service
        .request(1000, "config", None)
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(conf["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        conf["engines"][conf["engine"].as_str().unwrap()]["ready"],
        true,
        "{conf}"
    );
    service
        .submit(1000, &clip, "hevc", "source", "copy", "balanced")
        .await;
    service
        .submit(1000, &clip, "vp9", "source", "flac", "balanced")
        .await;
    service
        .submit(1001, &clip, "av1", "source", "copy", "balanced")
        .await;
    service
        .submit(1001, &clip, "", "source", "flac", "balanced")
        .await;
    service
        .submit(1000, &damaged, "hevc", "mkv", "aac", "balanced")
        .await;
    let idle = |jobs: &Vec<Value>| {
        jobs.iter()
            .all(|j| !matches!(j["status"].as_str().unwrap(), "waiting" | "running"))
    };
    let owner = service.wait(1000, idle).await;
    let other = service.wait(1001, idle).await;
    assert_eq!(owner.len(), 3);
    assert_eq!(other.len(), 2);
    verify_streams(&owner[0], &["hevc", "aac"]);
    verify_streams(&owner[1], &["vp9", "flac"]);
    verify_streams(&other[0], &["av1", "aac"]);
    verify_streams(&other[1], &["flac"]);
    for job in [&owner[0], &owner[1], &other[0], &other[1]] {
        assert_eq!(job["inputBytes"], original.len() as u64);
        let size = fs::metadata(job["result"].as_str().unwrap()).unwrap().len();
        assert_eq!(job["outputBytes"], size);
    }
    assert_eq!(
        owner[0]["result"],
        media.join("样片_hevc-2.mp4").to_str().unwrap()
    );
    assert_eq!(
        owner[1]["result"],
        media.join("样片_vp9.mkv").to_str().unwrap()
    );
    assert_eq!(fs::read(&clip).unwrap(), original);
    assert_eq!(fs::read_to_string(prior).unwrap(), "keep");
    assert_eq!(owner[2]["status"], "failed");
    assert!(owner[2]["error"].as_str().is_some_and(|s| !s.is_empty()));
    let retry = format!("jobs/{}/retry", owner[2]["id"].as_str().unwrap());
    assert_eq!(
        service
            .request(1001, &retry, Some(json!({})))
            .await
            .status(),
        404
    );
    fs::write(&damaged, &original).unwrap();
    assert_eq!(
        service
            .request(1000, &retry, Some(json!({})))
            .await
            .status(),
        204
    );
    let retried = service.wait(1000, idle).await;
    verify_streams(&retried[2], &["hevc", "aac"]);

    service
        .submit(1000, &long, "av1", "mkv", "copy", "background")
        .await;
    let running = |jobs: &Vec<Value>| {
        jobs.last().is_some_and(|j| {
            j["status"] == "running"
                && j["progress"].as_f64().unwrap_or_default() > 0.0
                && media
                    .join(format!("长视频_av1.mkv.{}.part", j["id"].as_str().unwrap()))
                    .is_file()
        })
    };
    let jobs = service.wait(1000, running).await;
    assert!(!unfinished.exists());
    let part = media.join(format!(
        "长视频_av1.mkv.{}.part",
        jobs[3]["id"].as_str().unwrap()
    ));
    let scan: Value = service
        .request(1000, "scan", Some(json!({"files":[part],"mode":"video"})))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(scan["files"], json!([]));
    let state = data.path().join("queue.json");
    let backup = data.path().join("queue.backup");
    fs::rename(&state, &backup).unwrap();
    fs::create_dir(&state).unwrap();
    let cancel = format!("jobs/{}/cancel", jobs[3]["id"].as_str().unwrap());
    assert_eq!(
        service
            .request(1000, &cancel, Some(json!({})))
            .await
            .status(),
        204
    );
    service.wait(1000, |_| !part.exists()).await;
    assert_eq!(service.jobs(1000).await[3]["status"], "running");
    fs::remove_dir(&state).unwrap();
    fs::rename(backup, state).unwrap();
    assert_eq!(service.wait(1000, idle).await[3]["status"], "canceled");
    assert!(!unfinished.exists());
    no_staging_dirs(media);

    let export = media.join("导出");
    let offline = media.join("临时离线");
    fs::create_dir(&export).unwrap();
    assert_eq!(
        service.request(1000, "jobs", Some(json!({"inputs":[long],"settings":{
            "mode":"video","codec":"av1","container":"mkv","audio":"copy","quality":"standard",
            "cpu":"background","output":export
        }}))).await.status(),
        201
    );
    let interrupted = service
        .wait(1000, |jobs| {
            jobs.last().is_some_and(|job| {
                job["status"] == "running" && job["progress"].as_f64().unwrap_or_default() > 0.0
            })
        })
        .await;
    let id = interrupted[4]["id"].as_str().unwrap();
    let old_name = format!("长视频_av1.mkv.{id}.part");
    let old_part = export.join(&old_name);
    let unrelated = export.join("unrelated.part");
    fs::write(&unrelated, b"keep").unwrap();
    assert!(old_part.is_file());
    service
        .submit(1000, &clip, "", "source", "opus", "balanced")
        .await;
    service.child.kill().await.unwrap();
    fs::rename(&export, &offline).unwrap();
    let service = Service::start(media, data.path()).await;
    let restored = service.wait(1000, idle).await;
    assert_eq!(restored[4]["status"], "failed");
    assert!(!unfinished.exists());
    verify_streams(&restored[5], &["opus"]);
    assert!(offline.join(&old_name).is_file());
    fs::rename(&offline, &export).unwrap();
    let retry = format!("jobs/{id}/retry");
    let action = |route| service.request(1000, route, Some(json!({})));
    assert_eq!(action("jobs/pause").await.status(), 204);
    assert_eq!(action(&retry).await.status(), 204);
    assert_eq!(service.jobs(1000).await[5]["status"], "waiting");
    assert!(old_part.is_file());
    assert_eq!(action("jobs/resume").await.status(), 204);
    let restarted = service
        .wait(1000, |jobs| {
            jobs[5]["status"] == "running" && !old_part.exists()
        })
        .await;
    let new_id = restarted[5]["id"].as_str().unwrap();
    assert_eq!(action(&format!("jobs/{new_id}/cancel")).await.status(), 204);
    assert_eq!(service.wait(1000, idle).await[5]["status"], "canceled");
    assert_eq!(fs::read(&unrelated).unwrap(), b"keep");
    fs::remove_file(unrelated).unwrap();
    no_staging_dirs(&export);
    no_staging_dirs(media);
}

#[tokio::test]
async fn hardware_queue_uses_detected_methods_and_codecs() {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        return;
    }
    let media = match std::env::var_os("FNOS_TEST_MEDIA_ROOT") {
        Some(root) => tempfile::tempdir_in(root).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let data = tempfile::tempdir().unwrap();
    let clip = media.path().join("硬编样片.mp4");
    ffmpeg(&clip, "1", "mpeg4", "aac");
    let service = Service::start(media.path(), data.path()).await;
    let config: Value = service
        .request(1000, "config", None)
        .await
        .json()
        .await
        .unwrap();
    let engine = &config["engines"][config["engine"].as_str().unwrap()];
    let hardware_job = |codec, method| {
        let mut request = json!({"inputs":[clip], "forceReencode":true, "settings":{
            "mode":"video", "codec":codec, "container":"mkv", "audio":"copy", "cpu":"balanced",
            "quality":"standard", "resolution":480
        }});
        if method == "legacy" {
            request["settings"]["hardware"] = json!(true);
        } else {
            request["settings"]["hardwareMethod"] = json!(method);
        }
        request
    };
    let invalid = service
        .request(1000, "jobs", Some(hardware_job("av1", "vaapi")))
        .await;
    assert_eq!(invalid.status(), 400);
    for (method, capability) in [
        ("legacy", "hardwareCodecs"),
        ("vaapi", "hardwareCodecs"),
        ("qsv", "qsvCodecs"),
    ] {
        let codecs = engine[capability].as_array().unwrap();
        for codec in ["hevc", "vp9"] {
            let response = service
                .request(1000, "jobs", Some(hardware_job(codec, method)))
                .await;
            if codecs.iter().any(|available| available == codec) {
                assert_eq!(response.status(), 201, "{}", response.text().await.unwrap());
                let jobs = service
                    .wait(1000, |jobs| {
                        jobs.last().is_some_and(|job| {
                            matches!(job["status"].as_str().unwrap(), "done" | "failed")
                        })
                    })
                    .await;
                let job = jobs.last().unwrap();
                verify_streams(job, &[codec, "aac"]);
                if method == "legacy" {
                    assert_eq!(job["settings"]["hardware"], true);
                } else {
                    assert_eq!(job["settings"]["hardwareMethod"], method);
                }
            } else {
                assert_eq!(response.status(), 503, "{}", response.text().await.unwrap());
            }
        }
    }
}

#[tokio::test]
async fn skips_marked_video_after_move_and_copy() {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        return;
    }
    let media = match std::env::var_os("FNOS_TEST_MEDIA_ROOT") {
        Some(root) => tempfile::tempdir_in(root).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let data = tempfile::tempdir().unwrap();
    let service = Service::start(media.path(), data.path()).await;
    let cases = [
        ("mkv", "libaom-av1", "aac", "hevc", "aac"),
        ("mp4", "libx265", "aac", "hevc", "aac"),
        ("mov", "mpeg4", "aac", "hevc", "aac"),
        ("webm", "libvpx-vp9", "libopus", "vp9", "opus"),
        ("ts", "mpeg2video", "aac", "hevc", "aac"),
    ];
    for (extension, input_video, input_audio, codec, _) in cases {
        let source = media.path().join(format!("原片_{codec}.{extension}"));
        ffmpeg(&source, "1", input_video, input_audio);
        service
            .submit(1000, &source, codec, "source", "copy", "balanced")
            .await;
    }
    let idle = |jobs: &Vec<Value>| {
        jobs.iter()
            .all(|j| !matches!(j["status"].as_str().unwrap(), "waiting" | "running"))
    };
    let converted = service.wait(1000, idle).await;
    let moved_dir = media.path().join("移动");
    fs::create_dir(&moved_dir).unwrap();
    let mut marked = Vec::new();
    assert_eq!(converted.len(), cases.len());
    for (job, (extension, _, _, codec, audio)) in converted.iter().zip(cases) {
        verify_streams(job, &[codec, audio]);
        let result = Path::new(job["result"].as_str().unwrap());
        assert_eq!(result.extension().unwrap(), extension);
        let moved = moved_dir.join(format!("重命名.{extension}"));
        let copy = media.path().join(format!("副本.{extension}"));
        fs::rename(result, &moved).unwrap();
        fs::copy(&moved, &copy).unwrap();
        marked.extend([moved, copy]);
    }
    assert_eq!(
        service
            .request(1000, "jobs/clear", Some(json!({})))
            .await
            .status(),
        204
    );
    let empty = service.request(1000, "jobs", None).await;
    let version = empty.headers()["etag"].clone();
    assert!(empty.json::<Vec<Value>>().await.unwrap().is_empty());
    let conditional = |owner| {
        service
            .client
            .get(format!("{}/api/jobs", service.url))
            .header("X-Trim-Userid", owner)
            .header("X-Trim-Isadmin", "false")
            .header("If-None-Match", version.clone())
            .send()
    };
    assert_eq!(conditional(1000).await.unwrap().status(), 304);
    assert_eq!(conditional(1001).await.unwrap().status(), 200);

    let settings = json!({"mode":"video", "codec":"hevc", "container":"mkv", "audio":"copy",
        "cpu":"balanced", "quality":"standard", "resolution":0});
    let submit = |body| service.request(1000, "jobs", Some(body));
    let scan = |mode, force_reencode| {
        service.request(1000, "scan", Some(json!({
            "folders": [media.path()], "recursive": true, "mode": mode, "forceReencode": force_reencode
        })))
    };
    let filtered = scan("video", false).await.json::<Value>().await.unwrap();
    assert_eq!(filtered["alreadyTranscoded"], marked.len());
    assert_eq!(filtered["unverified"], 0);
    assert_eq!(filtered["files"].as_array().unwrap().len(), cases.len());
    for (mode, force) in [("video", true), ("audio", false)] {
        let all = scan(mode, force).await.json::<Value>().await.unwrap();
        assert_eq!(all["alreadyTranscoded"], 0);
        assert_eq!(
            all["files"].as_array().unwrap().len(),
            marked.len() + cases.len()
        );
    }
    let response = submit(json!({"inputs": marked, "settings": settings})).await;
    assert_eq!(response.status(), 200);
    let filtered = response.json::<Value>().await.unwrap();
    assert_eq!(filtered["added"], 0);
    assert_eq!(filtered["alreadyTranscoded"], marked.len());
    assert_eq!(conditional(1000).await.unwrap().status(), 304);
    no_staging_dirs(media.path());
    no_staging_dirs(&moved_dir);
    assert_eq!(fs::read_dir(media.path()).unwrap().count(), 11);
    assert_eq!(fs::read_dir(&moved_dir).unwrap().count(), 5);

    let replaced = media.path().join("替换后.mp4");
    fs::copy(&marked[0], &replaced).unwrap();
    let before = service
        .request(
            1000,
            "scan",
            Some(json!({"files":[replaced], "mode":"video"})),
        )
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(before["alreadyTranscoded"], 1);
    fs::copy(media.path().join("原片_hevc.mp4"), &replaced).unwrap();
    assert_eq!(
        service
            .request(1000, "jobs/pause", Some(json!({})))
            .await
            .status(),
        204
    );
    let held = submit(json!({"inputs": [replaced, marked[0]], "settings": settings})).await;
    assert_eq!(held.status(), 201);
    let counts = held.json::<Value>().await.unwrap();
    assert_eq!(counts["added"], 1);
    assert_eq!(counts["alreadyTranscoded"], 1);
    fs::copy(&marked[0], &replaced).unwrap();
    assert_eq!(
        service
            .request(1000, "jobs/resume", Some(json!({})))
            .await
            .status(),
        204
    );
    let skipped = service.wait(1000, idle).await;
    let first = &skipped[0];
    assert_eq!(first["status"], "skipped");
    assert!(first.get("result").is_none());
    let reencode = format!("jobs/{}/reencode", first["id"].as_str().unwrap());
    assert_eq!(
        service
            .request(1001, &reencode, Some(json!({})))
            .await
            .status(),
        404
    );
    assert_eq!(
        service
            .request(1000, &reencode, Some(json!({})))
            .await
            .status(),
        204
    );
    let after = service.wait(1000, idle).await;
    assert_eq!(after.len(), skipped.len());
    assert_eq!(&after[..after.len() - 1], &skipped[1..]);
    let job = after.last().unwrap();
    assert_ne!(job["id"], first["id"]);
    assert_eq!(job["input"], first["input"]);
    assert_eq!(job["settings"], first["settings"]);
    assert_eq!(job["forceReencode"], true);
    verify_streams(job, &["hevc", "aac"]);
    let completed_action = format!("jobs/{}/reencode", job["id"].as_str().unwrap());
    assert_eq!(
        service
            .request(1000, &completed_action, Some(json!({})))
            .await
            .status(),
        409
    );

    assert_eq!(
        service
            .request(1000, "jobs/clear", Some(json!({})))
            .await
            .status(),
        204
    );
    assert!(service.jobs(1000).await.is_empty());
    assert_eq!(
        submit(json!({"inputs": marked[..1], "settings": settings, "forceReencode": true}))
            .await
            .status(),
        201
    );
    service
        .submit(1000, &marked[0], "", "source", "flac", "balanced")
        .await;
    let forced = service.wait(1000, idle).await;
    assert_eq!(forced[0]["forceReencode"], true);
    verify_streams(&forced[0], &["hevc", "aac"]);
    verify_streams(&forced[1], &["flac"]);
}

#[tokio::test]
async fn pauses_running_ffmpeg_and_holds_only_the_selected_account() {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .is_err()
    {
        return;
    }
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let long = media.path().join("长样片.mp4");
    let next_long = media.path().join("第二段长样片.mp4");
    let short = media.path().join("短样片.mp4");
    ffmpeg(&long, "30", "mpeg4", "aac");
    fs::copy(&long, &next_long).unwrap();
    ffmpeg(&short, "1", "mpeg4", "aac");
    let mut service = Service::start(media.path(), data.path()).await;
    service
        .submit(1000, &long, "hevc", "mkv", "copy", "background")
        .await;
    let jobs = service
        .wait(1000, |jobs| {
            jobs[0]["canPause"] == true && jobs[0]["writtenBytes"].as_u64().is_some()
        })
        .await;
    let id = jobs[0]["id"].as_str().unwrap();
    let pause = format!("jobs/{id}/pause");
    let resume = format!("jobs/{id}/resume");
    assert_eq!(
        service
            .request(1001, &pause, Some(json!({})))
            .await
            .status(),
        404
    );
    assert_eq!(
        service
            .request(1000, &pause, Some(json!({})))
            .await
            .status(),
        204
    );
    let paused = service
        .wait(1000, |jobs| jobs[0]["status"] == "paused")
        .await;
    service
        .submit(1000, &next_long, "hevc", "mkv", "copy", "background")
        .await;
    let staging = fs::read_dir(media.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "part")
        })
        .unwrap();
    let size = fs::metadata(&staging).unwrap().len();
    sleep(Duration::from_millis(600)).await;
    let jobs = service.jobs(1000).await;
    assert_eq!(jobs[0]["progress"], paused[0]["progress"]);
    assert_eq!(jobs[0]["writtenBytes"], paused[0]["writtenBytes"]);
    assert_eq!(fs::metadata(&staging).unwrap().len(), size);
    assert_eq!(jobs[1]["status"], "waiting");
    assert_eq!(
        service
            .request(1000, &resume, Some(json!({})))
            .await
            .status(),
        204
    );
    let next = service
        .wait(1000, |jobs| {
            jobs[0]["status"] == "done" && jobs[1]["canPause"] == true
        })
        .await;
    verify_streams(&next[0], &["hevc", "aac"]);
    let next_id = next[1]["id"].as_str().unwrap();
    assert_eq!(
        service
            .request(1000, &format!("jobs/{next_id}/pause"), Some(json!({})))
            .await
            .status(),
        204
    );
    service
        .wait(1000, |jobs| jobs[1]["status"] == "paused")
        .await;
    assert_eq!(
        service
            .request(1000, "jobs/pause", Some(json!({})))
            .await
            .status(),
        204
    );
    assert_eq!(
        service
            .request(1000, "jobs/resume", Some(json!({})))
            .await
            .status(),
        204
    );
    service
        .wait(1000, |jobs| jobs[1]["status"] == "running")
        .await;
    assert_eq!(
        service
            .request(1000, "jobs/pause", Some(json!({})))
            .await
            .status(),
        204
    );
    service
        .wait(1000, |jobs| jobs[1]["status"] == "paused")
        .await;
    service
        .submit(1000, &short, "hevc", "mkv", "copy", "balanced")
        .await;
    let waiting = service.jobs(1000).await;
    let waiting_id = waiting[2]["id"].as_str().unwrap();
    assert_eq!(waiting[2]["status"], "waiting");
    assert!(waiting[2].get("pauseOverride").is_none());
    for (action, expected) in [("resume", Some(false)), ("pause", None)] {
        assert_eq!(
            service
                .request(
                    1000,
                    &format!("jobs/{waiting_id}/{action}"),
                    Some(json!({}))
                )
                .await
                .status(),
            204
        );
        let jobs = service.jobs(1000).await;
        assert_eq!(jobs[1]["status"], "paused");
        assert_eq!(jobs[2]["status"], "waiting");
        assert_eq!(jobs[2]["pauseOverride"].as_bool(), expected);
    }
    assert_eq!(
        service
            .request(1000, &format!("jobs/{next_id}/resume"), Some(json!({})))
            .await
            .status(),
        204
    );
    let resumed = service
        .wait(1000, |jobs| jobs[1]["status"] == "running")
        .await;
    assert_eq!(resumed[1]["pauseOverride"], false);
    assert_eq!(resumed[2]["status"], "waiting");
    assert!(resumed[2].get("pauseOverride").is_none());
    assert_eq!(
        service
            .request(1000, "jobs/pause", Some(json!({})))
            .await
            .status(),
        204
    );
    service
        .wait(1000, |jobs| jobs[1]["status"] == "paused")
        .await;
    service
        .submit(1001, &short, "", "source", "flac", "balanced")
        .await;
    assert_eq!(
        service
            .request(1000, "jobs/cancel", Some(json!({})))
            .await
            .status(),
        204
    );
    let canceled = service
        .wait(1000, |jobs| {
            jobs[1]["status"] == "canceled" && jobs[2]["status"] == "canceled"
        })
        .await;
    assert_eq!(canceled[0]["status"], "done");
    no_staging_dirs(media.path());

    service
        .submit(1000, &short, "hevc", "mkv", "copy", "balanced")
        .await;
    service.wait(1001, |jobs| jobs[0]["status"] == "done").await;
    let held = service.request(1000, "jobs", None).await;
    assert_eq!(held.headers()["x-queue-paused"], "1");
    assert_eq!(
        held.json::<Vec<Value>>().await.unwrap()[3]["status"],
        "waiting"
    );
    service.child.kill().await.unwrap();
    let restored = Service::start(media.path(), data.path()).await;
    assert_eq!(
        restored.request(1000, "jobs", None).await.headers()["x-queue-paused"],
        "1"
    );
    let restored_jobs = restored.jobs(1000).await;
    assert_eq!(restored_jobs[3]["status"], "waiting");
    let id = restored_jobs[3]["id"].as_str().unwrap();
    assert_eq!(
        restored
            .request(1000, &format!("jobs/{id}/resume"), Some(json!({})))
            .await
            .status(),
        204
    );
    restored
        .wait(1000, |jobs| jobs[3]["status"] == "done")
        .await;
    assert_eq!(
        restored.request(1000, "jobs", None).await.headers()["x-queue-paused"],
        "1"
    );
}
