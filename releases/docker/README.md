# Docker（Rust 版）

```bash
docker compose -f releases/docker/docker-compose.yml up -d --build
```

打开 <http://localhost:57860>，在「设置 → 库文件夹」里添加 `/library`。

说明：

- 镜像里只有约 11 MB 的 Rust 可执行文件，没有 Python / torch。首次使用某个模型时会联网下载权重（SigLIP2-B 约 1.4 GB），存放在 `imgsearch-data` 卷的 `models/` 目录，之后离线可用。
- 国内网络加 `HF_ENDPOINT=https://hf-mirror.com`（compose 里已带）。
- 容器内以 `IMGSEARCH_BIND=0.0.0.0` 监听；搜索、缩略图、原图读取对局域网开放，改配置、打开访达、退出这类会动到宿主机的接口只接受回环地址，容器外访问会返回 403。
- 端口冲突改 `ports` 的左边，例如 `8080:57860`。
