# 第三方组件

## 飞牛 JS SDK

`web/trim-app.js` 来自飞牛发布的 `@trimjs/web-app` 0.7.0。原包的 README 声明采用 MIT 许可，分发的 JavaScript 保留了包名和版本。[原始发布包](https://www.npmjs.com/package/@trimjs/web-app/v/0.7.0) · [SDK 许可声明](https://unpkg.com/@trimjs/web-app@0.7.0/README.md#license)

```text
MIT License

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## FFmpeg

内置版的 FFmpeg 和 FFprobe 来自 FFmpeg-Builds 的 GPLv3 构建。安装包中的 `ffmpeg/LICENSE.txt` 保留了上游许可，`ffmpeg/sources.txt` 记录了二进制版本、源码、构建脚本和归档校验值。系统版调用 NAS 上已有的 FFmpeg 和 FFprobe。[版本锁](scripts/ffmpeg-lock.json) · [上游发布](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/autobuild-2026-12-04-12-45)
