# 从 Python 版迁移到 Rust 版

Python 版（FastAPI + torch + open_clip）已归档到 [`legacy/`](legacy/)，不再维护。
Rust 版功能等价并修掉了若干问题，升级时注意下面几点。

## 必须知道的三件事

1. **索引要重建一次。** Python 版索引是 `~/.imgsearch/cache__<模型>.pkl`，Rust 版是
   `~/.imgsearch/index__<模型>.bin`，格式不同、互不读取。库目录列表（`config.json`）和
   **缩略图**（`~/.imgsearch/thumbs/`，按路径 sha1 命名）两边通用，不用删。
   第一次启动后点一次「重建 / 更新索引」即可（这台机器 4470 张约 4.5 分钟）。
2. **CLIP 档位没有了。** Rust 版只提供 SigLIP2-B / L / SO400M。SigLIP2 原生多语言，
   检索质量不低于 CLIP；旧的 `cache__ViT-B-32.pkl`、`cache__ViT-L-14.pkl` 可以删掉。
3. **不再需要 Python / torch。** 可执行文件约 11 MB；模型权重仍然复用
   `~/.cache/huggingface/hub/models--timm--ViT-*` 或 `~/.imgsearch/models/`，不用重新下载。

## 行为变化

| 项目 | Python 版 | Rust 版 |
|---|---|---|
| 启动时强制回到 SigLIP2-B | 是（`gui.py` 每次启动写回默认模型） | 否，按 `config.json` 里的模型启动 |
| 每次搜索重读索引文件 | 是 | 否，索引常驻内存，保存后才失效 |
| 索引期间搜索 | 与索引共用模型锁，会被整批编码挡住 | 编码按批取锁，搜索能插进来 |
| 孤儿缩略图 | 从不清理 | 每次索引后按库目录清理（根目录缺失时跳过） |
| 失败文件 | 记 `failed.json`，界面看不到 | 界面显示「失败」计数，可一键重试 |
| 写配置/索引 | 非原子 | 临时文件 + rename |
| PSD / PSB | psd-tools 合成图层 | 自带流式读取器读合并图（PSB 可达数 GB）；与 psd-tools 合成结果余弦 0.996–1.0 |
| 关闭标签页退出 | 是 | 是（刷新有守卫） |
| 局域网访问 | 需要改代码里的 host | `IMGSEARCH_BIND=0.0.0.0`，敏感接口仍限回环 |

## 一致性

同一模型、同一输入，Rust 版与 Python 版的向量：

- 文字：余弦 1.0，token id 完全一致（含 HTML 实体、全角字符、标点的清洗规则）
- 图片：余弦 0.995–1.0

差异只影响「与旧索引混用」的场景；重建索引后不存在这个问题。

## 迁移步骤

```bash
# 1. 备份旧数据（可选）
cp -R ~/.imgsearch ~/.imgsearch.bak

# 2. 构建并安装 Rust 版
bash scripts/build_app.sh
rm -rf /Applications/imgsearch.app && cp -R releases/macos/imgsearch.app /Applications/

# 3. 启动后点「重建 / 更新索引」
open -a imgsearch
```

旧版 `/Applications/imgsearch.app`（AppleScript 启动器 + venv）可以直接替换；
它依赖的 `releases/macos/launch.sh` 等文件现在在 `legacy/releases/macos/`。

## 回退

`legacy/` 里是完整的 Python 版源码、启动器和 CI 配置，按 `legacy/MIGRATION.md` 重新搭 venv 即可。
