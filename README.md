# 飞牛 fnOS 视频转码压缩

在飞牛 NAS 上批量转码和压缩视频，支持 HEVC、VP9、AV1 和纯音频导出。关闭页面后，NAS 上的队列继续运行。支持 fnOS 1.2.0401 及以上版本，适用于 x86_64 和 ARM64。

[下载发布版本](https://github.com/Tangent-90C/fnos-video-transcode/releases) · [从源码构建](#构建)

![视频转码压缩队列，显示转码中、等待和完成的示例任务](docs/queue.png)

## 安装

在 [Releases](https://github.com/Tangent-90C/fnos-video-transcode/releases) 查看可用安装包。按 NAS 架构选择 FPK，在飞牛应用中心选择「手动安装」，随后从飞牛桌面打开「视频转码压缩」。若版本仅提供源码，可在 Linux 上构建本机测试用的 FPK。

| 包名后缀 | 说明 |
| --- | --- |
| `amd64.fpk` | x86_64，内置 FFmpeg |
| `arm64.fpk` | ARM64，内置 FFmpeg |
| `amd64-system.fpk` | x86_64，使用 NAS 上的 FFmpeg |
| `arm64-system.fpk` | ARM64，使用 NAS 上的 FFmpeg |

## 功能

- 默认使用 HEVC 和标准画质，保留原分辨率和音轨。可选择 VP9、AV1 或缩放画面。原容器与编码不兼容时输出 MKV。纯音频支持 AAC、Opus 和 FLAC。
- 通过飞牛文件选择器选取并授权素材、文件夹和导出目录，可递归扫描子目录。可导出到源目录或指定目录，重名时追加序号。
- 扫描时显示已找到的文件数量、最近的文件名和转码标记检查进度，可随时取消。连续 120 秒没有找到新文件或完成检查才会超时。每批最多 10,000 个文件。
- 导入时识别本应用写入的转码标记，执行前复查已有成品，也可勾选「强制重新转码」。旧版无标记文件按普通视频处理。
- NAS 按顺序处理队列，页面显示实时进度和已生成大小。支持单项及全队列暂停、继续，以及二次确认后取消当前账号的全部未完成任务。
- 连接中断时保留上次读取的队列并自动重试，恢复后清除连接提示。若提示登录失效，请从飞牛桌面重新打开应用，无需重启转码服务。
- 成功验收输出后可选删除原片，默认关闭。遇到源文件坏帧并恢复编码时，可单独允许验证通过后删除。
- 均衡档默认限制到一半可用逻辑核，单核时使用约 50% 的 CPU 时间。后台档以较低调度优先级使用约 25% 的单核 CPU 时间。

## 转码引擎

内置版包含 FFmpeg 9.1 分支构建，完整版本和构建来源记录在 `scripts/ffmpeg-lock.json`。应用从 `/usr/local/bin`、`/usr/bin`、`/usr/trim/bin` 和 `/usr/trim/lib/mediasrv/bin` 分别检测 FFmpeg 和 FFprobe。内置版在系统 FFprobe 不可用时可用内置 FFprobe 读取媒体信息。AV1 支持 `libaom-av1` 或 `libsvtav1`，其余编码需要 `libx265`、`libvpx-vp9`、AAC、Opus 和 FLAC。管理员可在「新建转码」的「转码引擎」中查看检测结果并切换引擎。重启应用会重新检测。

默认使用软件编码。启动时，应用用短片探测各 FFmpeg 的 HEVC 和 VP9 编码能力。「编码方式」会按当前引擎和所选视频编码，显示通过探测的 VAAPI 和 Intel QSV。飞牛 Intel 核显可使用系统提供的 libva 和 iHD 驱动，QSV 还需要可用的 Intel 媒体运行时。安装包通过 `render` 附加组访问渲染设备。硬编支持 8 位和 10 位 4:2:0 输入，10 位输出需要驱动支持对应编码配置。视频解码和音频处理由 CPU 完成。

## 构建

需要 Linux、Rust、Zig、cargo-zigbuild、Python 3.11+、curl 和 fnpack。CI 使用 Rust 1.100.0、Zig 0.16.0、cargo-zigbuild 0.24.1 和 fnpack 1.3.4。构建脚本使用 Cargo 锁文件，为两个架构生成动态链接的服务程序，最低需要系统 glibc 2.28。[fnpack 下载](https://developer.fnnas.com/docs/cli/fnpack/)

```bash
rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
python3 scripts/build.py --arch amd64
python3 scripts/build.py --arch arm64
python3 scripts/build.py --arch amd64 --system-ffmpeg
python3 scripts/build.py --arch arm64 --system-ffmpeg
```

构建将 FPK 和 SHA-256 文件写入 `dist/`。默认生成本地调试用的无签名包。填写发布版本的 `--version-tag v0.2.21` 可校验标签与构建版本，配置飞牛开发者证书后加 `--sign` 可生成签名包。[飞牛应用签名](https://developer.fnnas.com/docs/quick-started/app-signing/)

内置版构建会按版本锁校验 FFmpeg 归档，保留 GPL 许可证和源码信息。下载归档缓存到 `.cache/ffmpeg/`，也可用 `--ffmpeg-archive` 指定同一份归档。

## 本地检查

```bash
cargo test --locked
cargo run --locked -- -dev-root /path/to/media -data /path/to/test-state
```

本地开发入口为 `http://127.0.0.1:19160/app/video-transcode/`。本地可用 API 测试指定媒体目录，页面的文件和目录选择需要飞牛 OS。安装包只通过飞牛网关服务，队列和服务日志保存在 `TRIM_PKGVAR`。重启保留账号级暂停状态，已中断的任务可重试。

0.2 版可读取 0.1.5 的队列。FFmpeg 在导出目录直接写入 `.part` 文件，成功后发布为正常文件名。导出目录需支持不覆盖的原子改名或硬链接。服务中断后，应用会在原转码任务重新执行时清理能确认归属的 `.part`。卸载向导默认保留队列和日志。

## 许可

项目源码采用 [MIT 许可](LICENSE)。飞牛 SDK 和内置 FFmpeg 的来源及许可见 [第三方组件](THIRD_PARTY_NOTICES.md)。
