# 模型说明

Rust 版使用 SigLIP2（`timm/ViT-*-SigLIP2-*`），权重是 fp32 safetensors。

| 设置里的档位 | 目录名 / 下载仓库 | 权重 | 输入 | 向量维度 | 层数 |
|---|---|---|---|---|---|
| SigLIP2-B（默认） | `ViT-B-16-SigLIP2-256` | 1.4 GB | 256px | 768 | 12 |
| SigLIP2-L | `ViT-L-16-SigLIP2-384` | 3.3 GB | 384px | 1024 | 24 |
| SigLIP2-SO400M | `ViT-SO400M-16-SigLIP2-384` | 4.3 GB | 384px | 1152 | 27 |

层数、维度在加载时从权重文件头读取并校验，规格表写错也不会截断模型。

每个模型需要两个文件：

- `open_clip_model.safetensors`（权重）
- `tokenizer.json`（文字搜图用；只用「以图搜图」时可不放）

## 查找顺序

1. `$IMGSEARCH_MODELS/<模型名>/`
2. `$IMGSEARCH_HOME/models/<模型名>/`（默认 `~/.imgsearch/models/<模型名>/`）
3. HuggingFace 缓存快照 `~/.cache/huggingface/hub/models--timm--<模型名>/snapshots/*/`

都不存在时，首次使用该模型会自动下载（先试 `HF_ENDPOINT`，再试 `hf-mirror.com`，最后 `huggingface.co`），
下载到 `~/.imgsearch/models/<模型名>/`，之后完全离线。

## 手动放置（离线机器）

```bash
BASE=https://hf-mirror.com/timm/ViT-B-16-SigLIP2-256/resolve/main   # 能直连 HF 就换回 huggingface.co
D=~/.imgsearch/models/ViT-B-16-SigLIP2-256
mkdir -p "$D"
for f in open_clip_model.safetensors tokenizer.json; do
  curl -L -o "$D/$f" "$BASE/$f"
done
```

放好后启动即用，全程不联网。「设置 → 模型存放位置」能看到当前加载路径和推荐目录。

## 换机器

- 索引 `~/.imgsearch/index__*.bin`、缩略图、配置可以直接拷（配置里的库目录是绝对路径，路径变了要在设置里改）。
- 权重拷 `~/.imgsearch/models/` 或整个 `~/.cache/huggingface/hub/models--timm--*`。
- 只有可执行文件需要按平台重新构建（见 DEPLOY.md）。

## 精度与一致性

Rust 版与 Python 版用同一份权重、同样的预处理规则（PIL 风格 bicubic 缩放、
`canonicalize` 文本清洗、末位池化），实测文字向量余弦 1.0、图片向量 0.995–1.0。
