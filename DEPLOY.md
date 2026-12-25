# 部署指南

## macOS（Apple Silicon）

```bash
bash scripts/build_app.sh                       # 构建 + 组装 + ad-hoc 签名
cp -R releases/macos/imgsearch.app /Applications/
open -a imgsearch
```

- 应用是 `LSUIElement`（不占 Dock），启动后自己打开浏览器；再启动一次会直接打开已有实例的页面。
- 默认只监听 `127.0.0.1:57860`。端口在「设置 → 端口」或 `~/.imgsearch/config.json` 里改。
- 关闭网页标签页会退出应用（刷新有守卫）；也可以点右上角 ⏻。

### 开机自启（可选）

```bash
cp releases/macos/com.cc.imgsearch.plist ~/Library/LaunchAgents/   # 需自行创建，见下
launchctl load -w ~/Library/LaunchAgents/com.cc.imgsearch.plist
```

`~/Library/LaunchAgents/com.cc.imgsearch.plist`：

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.cc.imgsearch</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Applications/imgsearch.app/Contents/MacOS/imgsearch</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>EnvironmentVariables</key>
  <dict><key>IMGSEARCH_NO_BROWSER</key><string>1</string></dict>
</dict>
</plist>
```

## 命令行 / Linux

```bash
cd native && cargo build --release
./target/release/imgsearch
```

- Linux / Windows 用 `image` crate 解码（JPEG/PNG/GIF/WebP/TIFF/BMP/ICO）+ 自带 PSD/PSB 读取器；
  HEIC/AVIF/RAW 需要系统解码器，macOS 才有。
- 没有 Metal 时走 CPU，索引速度取决于核数。
- 局域网访问：`IMGSEARCH_BIND=0.0.0.0`。

## Docker

```bash
docker compose -f releases/docker/docker-compose.yml up -d --build
```

镜像里只有约 11 MB 的可执行文件；首次使用模型会联网下载到 `imgsearch-data` 卷。
容器内以 `0.0.0.0` 监听，但改配置、打开访达、退出这类接口只接受回环地址。

## 数据与备份

| 内容 | 路径 |
|---|---|
| 索引（每模型一份） | `~/.imgsearch/index__<模型名>.bin` |
| 缩略图 | `~/.imgsearch/thumbs/` |
| 配置 / 失败记录 | `~/.imgsearch/config.json`、`failed.json` |
| 模型权重 | `~/.imgsearch/models/` 或 `~/.cache/huggingface/hub/models--timm--*` |

`IMGSEARCH_HOME` 可以把数据目录整体挪到别处（外置盘、NAS）。

## 常见问题

**端口被占用**：改 `config.json` 的 `port`，或设置里改。

**索引卡住**：单个文件解码 45 秒、编码 60 秒超时会记为失败并继续；
如果整体没有进展，看 `~/.imgsearch/` 所在磁盘空间和库目录是否可读。

**模型下载失败**：设 `HF_ENDPOINT=https://hf-mirror.com`，或按 MODELS.md 手动放置。
