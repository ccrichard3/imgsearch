# imgsearch

一个跑在自己机器上的图片搜索工具。给它一个文件夹，它就能让你用**图片**或者**一句话**去搜。

不上传、不联网（除了第一次下模型），索引就放在本地。

- 丢一张图进去 → 找相似的
- 打一句「海边的日落」→ 也能找出来
- 中文、英文、日文、韩文都能直接搜，不用先翻译

## 这一版是什么

3.0 是 **Rust 重写版**：单个约 11 MB 的可执行文件，没有 Python、没有 torch，
模型推理由 [candle](https://github.com/huggingface/candle) 在 Metal（Apple Silicon）/ CPU 上跑
SigLIP2。Python 版已归档到 [`legacy/`](legacy/)，升级方式见 [MIGRATION.md](MIGRATION.md)。

## 为什么是它

- **真的是本地**：图片不出机器，索引在 `~/.imgsearch/`
- **增量索引**：只处理新增和改动的图，删掉的会自动从索引里剔除，同时清理孤儿缩略图
- **格式管够**：macOS 上走系统 ImageIO（JPG/PNG/TIF/BMP/GIF/WEBP/HEIC/HEIF/AVIF/RAW/ICO/JP2…），
  另带 PSD/PSB 合并图读取器（PSB 可达数 GB，流式读取不整文件进内存）
- **多模型**：SigLIP2-B / L / SO400M，各自独立索引，换来换去不用重建
- **国内友好**：模型下载自动尝试 `hf-mirror.com`
- **皮实**：单个坏文件（解码卡死、编码卡死）有超时和失败记录，不会拖垮整次索引；索引线程崩溃不会让状态卡在「索引中」

## 跑起来

### 方式一：macOS 应用（推荐）

```bash
bash scripts/build_app.sh          # 构建并组装 releases/macos/imgsearch.app
cp -R releases/macos/imgsearch.app /Applications/
open -a imgsearch                   # 启动后自动打开浏览器
```

已经装了的话直接双击 `/Applications/imgsearch.app`。再点一次不会重复启动，会直接打开已有实例的页面。

### 方式二：命令行

```bash
cd native && cargo build --release
./target/release/imgsearch          # http://127.0.0.1:57860
```

### 方式三：Docker

```bash
docker compose -f releases/docker/docker-compose.yml up -d --build
```

详见 [releases/docker/README.md](releases/docker/README.md)。

## 模型怎么选

| 模型 | 权重 | 输入 | 维度 | 适合 |
|---|---|---|---|---|
| **SigLIP2-B**（默认） | 1.4 GB | 256px | 768 | 日常，最快 |
| SigLIP2-L | 3.3 GB | 384px | 1024 | 精度/速度均衡 |
| SigLIP2-SO400M | 4.3 GB | 384px | 1152 | 最强 |

打开「设置 → 检索模型」切换；本机没有的模型点「下载缺失模型」，下载完再切。
手动放置、离线使用见 [MODELS.md](MODELS.md)。Python 版的两个 CLIP 档位在 Rust 版不再提供。

## 数据在哪

- 索引：`~/.imgsearch/index__<模型名>.bin`（每个模型一份）
- 缩略图：`~/.imgsearch/thumbs/<sha1(路径)>.jpg`
- 配置：`~/.imgsearch/config.json`（库目录、端口、当前模型）
- 失败记录：`~/.imgsearch/failed.json`（改动前不再重试；设置里可「重试失败项」）

删掉 `~/.imgsearch/` 就等于清空重建。

## 常用环境变量

| 变量 | 作用 |
|---|---|
| `IMGSEARCH_HOME` | 数据目录（默认 `~/.imgsearch`） |
| `IMGSEARCH_MODELS` | 手动模型目录（优先级最高） |
| `IMGSEARCH_BIND` | 监听地址，默认 `127.0.0.1`；局域网用 `0.0.0.0` |
| `IMGSEARCH_NO_BROWSER=1` | 启动时不打开浏览器 |
| `HF_ENDPOINT` | 模型下载镜像，例如 `https://hf-mirror.com` |

`IMGSEARCH_BIND=0.0.0.0` 时，搜索、缩略图、原图读取对局域网开放；
改配置、打开访达、退出这类会动到本机的接口只接受回环地址（其它来源返回 403）。

## 性能（实测）

这台 Apple Silicon Mac、Metal、4470 张图（含 480 MB 的 PSD 和 4.4 GB 的 PSB）：

- 全量索引：约 17 张/秒，4.5 分钟；模型加载 0.5–3 秒
- 文字搜索：20–60 毫秒
- 以图搜图：约 170 毫秒（含上传与解码）

和 Python 版的一致性（同一模型、同一张图/同一句话）：

- 文字向量：余弦相似度 1.0，token id 完全一致
- 图片向量：余弦相似度 0.995–1.0（差异来自解码与缩放的实现细节）

## 自己构建

```bash
cd native && cargo build --release          # 可执行文件
cd native && cargo build --release --features imagecrate   # 强制使用可移植解码后端（测试用）
```

## 相关链接

- [快速上手](./QUICK_START.md)
- [从 Python 版迁移](./MIGRATION.md)
- [模型说明](./MODELS.md)
- [部署指南](./DEPLOY.md)

## 许可证

MIT

## 致谢

- [SigLIP 2](https://huggingface.co/timm/ViT-B-16-SigLIP2-256) —— 检索模型
- [candle](https://github.com/huggingface/candle) —— Rust 推理框架
- [HuggingFace](https://huggingface.co/) / [hf-mirror.com](https://hf-mirror.com/) —— 模型托管与国内镜像

## 使用趋势

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="traffic/views-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="traffic/views.svg" />
  <img alt="使用趋势" src="traffic/views.svg" />
</picture>
