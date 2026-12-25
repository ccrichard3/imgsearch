# Python 版（已归档）

这里是不再维护的 Python 实现（FastAPI + torch + open_clip），保留作参考和回退。

- `app.py` / `gui.py`：核心与 Web 服务
- `selftest.py`、`build_release.py`、`build_standalone.sh`、`requirements*.txt`：自检与打包
- `MIGRATION.md`、`DEPLOY.md`：Python 版的迁移与部署说明
- `releases/`：Python 版的 macOS 启动器、Linux / NAS / Windows / Docker 部署脚本
- `workflows/`：Python 版的 GitHub Actions（PyInstaller 打包、镜像构建）

当前版本是仓库根目录的 Rust 实现（`native/`），两者索引格式不同：Python 版用
`~/.imgsearch/cache__<模型>.pkl`，Rust 版用 `~/.imgsearch/index__<模型>.bin`，
升级后需要重新建一次索引；缩略图目录 `~/.imgsearch/thumbs/` 两边通用。
