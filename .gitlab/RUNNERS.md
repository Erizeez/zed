# GitLab CI Runner 配置指南

本仓库的 `.gitlab-ci.yml` 需要三个 **self-hosted shell executor** runner，分别对应 macOS、Windows、Linux。每个 runner 通过 tag 路由对应的构建 job。

本文档自包含，可直接交给 AI 或运维人员在对应环境的机器上执行。

## 速查表

| Runner | Tag | Executor | 用途 |
|--------|-----|----------|------|
| macOS  | `macos`  | shell | Zed 客户端 `.dmg` + macOS remote_server |
| Windows | `windows` | shell | Zed 客户端 `.exe` + Windows remote_server |
| Linux  | `linux`   | shell | Linux remote_server（静态 musl） |

---

## 通用要求（三个 runner 都要做）

### 1. 必须配置 `cache_dir`

Shell executor 默认不落盘缓存。必须在 `config.toml` 里设置 `cache_dir` 指向一个**持久可写**的目录，否则 `.gitlab-ci.yml` 里的 `cache:` 配置无法生效，每次构建都从零编译（Zed 有 230+ crate，从零编译要 30+ 分钟）。

注册完成后，编辑 runner 的 `config.toml`（位置见各平台小节），在对应 `[[runners]]` 块内加一行：

```toml
[[runners]]
  name = "..."
  url = "..."
  token = "..."
  executor = "shell"
  cache_dir = "<持久可写目录>"   # ← 关键
```

### 2. 缓存策略说明

`.gitlab-ci.yml` 缓存以下目录，按 `Cargo.lock` 哈希 + job 名做 key：

- `target/` — 编译产物（最重）
- `.cargo-home/registry/` — 依赖源码
- `.cargo-home/git/` — git 依赖
- `.rustup-home/` — Rust 工具链

依赖不变时缓存命中，仅增量编译。三平台各自一份缓存（`target/` 二进制不兼容，不能混用）。

### 3. Rust 工具链

- 仓库根目录 `rust-toolchain.toml` 锁定 Rust **1.95.0**，profile 为 `minimal`，预声明 `x86_64-unknown-linux-musl` 和两个 WASM target。
- runner 上装 rustup 即可，具体版本由 `rust-toolchain.toml` 自动接管（首次构建会自动下载安装）。
- GitLab CI 会把 `CARGO_HOME` 和 `RUSTUP_HOME` 重定向到 workspace 内（`.cargo-home` / `.rustup-home`），因此首次构建后工具链会被缓存，后续构建秒级恢复。

---

## macOS Runner（tag: `macos`）

### 预装

```bash
# 1. Xcode Command Line Tools（bundle-mac 依赖 hdiutil / codesign / notarytool / dsymutil）
xcode-select --install

# 2. Node.js + npm（bundle-mac 末尾执行 npm install -g dmg-license）
brew install node

# 3. Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

### 注册并配置

```bash
brew install gitlab-runner

gitlab-runner register
#   URL:       你的 GitLab 实例地址
#   Token:     项目 Settings > CI/CD > Runners 里获取
#   Executor:  shell
#   Tags:      macos

gitlab-runner install   # 装成 launchd 服务
gitlab-runner start
```

注册后编辑 `~/.gitlab-runner/config.toml`，给 `[[runners]]` 加 `cache_dir`：

```toml
[[runners]]
  executor = "shell"
  cache_dir = "/usr/local/var/gitlab-cache"   # 或任意持久可写目录
  tags = ["macos"]
```

重启 runner：`gitlab-runner restart`。

---

## Windows Runner（tag: `windows`）

### 预装（Zed 脚本硬编码了以下路径，版本/位置必须匹配）

以下三项必须精确安装到默认路径，`script/bundle-windows.ps1` 直接引用：

| 依赖 | 要求 | 脚本引用位置 |
|------|------|-------------|
| **Visual Studio 2022 Community** | 必须是 Community 版（非 Build Tools），含「C++ 桌面开发」负载 | `bundle-windows.ps1:43` 硬编码 `C:\Program Files\Microsoft Visual Studio\2022\Community\...` |
| **Inno Setup 6** | 默认装到 `C:\Program Files (x86)\Inno Setup 6\` | `bundle-windows.ps1:317` 硬编码 `ISCC.exe` 路径 |
| **Windows SDK 10.0.26100.0** | 具体 build 号必须匹配 | `bundle-windows.ps1:197` 硬编码 `Windows Kits\10\bin\10.0.26100.0\x64` 下的 `makeAppx.exe` |

另外还需要：

- **Git**（`https://git-scm.com`）
- **Node.js + npm**（生成 licenses 用）
- **Rust**：`winget install Rustlang.Rustup` 或访问 `https://rustup.rs`

以管理员 PowerShell 安装 gitlab-runner：

```powershell
# 创建工作目录
New-Item -Path "C:\GitLab-Runner" -ItemType Directory -Force
cd C:\GitLab-Runner

# 下载 gitlab-runner（Windows 二进制）
Invoke-WebRequest -Uri "https://gitlab-runner-downloads.s3.amazonaws.com/latest/binaries/gitlab-runner-windows-amd64.exe" -OutFile "gitlab-runner.exe"

# 注册
.\gitlab-runner.exe register
#   URL:       你的 GitLab 实例地址
#   Token:     项目 Settings > CI/CD > Runners 里获取
#   Executor:  shell
#   Tags:      windows

# 装成服务并启动
.\gitlab-runner.exe install
.\gitlab-runner.exe start
```

注册后编辑 `C:\GitLab-Runner\config.toml`，给 `[[runners]]` 加 `cache_dir`：

```toml
[[runners]]
  executor = "shell"
  cache_dir = "C:\\gitlab-cache"
  tags = ["windows"]
```

重启：`.\gitlab-runner.exe restart`。

> **关于默认 shell**：Windows shell executor 默认用 PowerShell（pwsh 或 Windows PowerShell）。`.gitlab-ci.yml` 的 Windows job 脚本是 pwsh 语法（`$env:CI = $null`），需确保 runner 上有 PowerShell。Windows 10/11 自带 Windows PowerShell 5.1；如装了 PowerShell 7+ 更佳。

---

## Linux Runner（tag: `linux`, `docker-exec`）

Linux runner 使用 **docker executor**（非 shell executor），job 指定 `image: ubuntu:22.04`。所有编译依赖在 `before_script` 里通过 apt 安装（`clang cmake make llvm musl-tools curl ca-certificates binutils`），rustup 在 job 内自动安装。因此 runner 主机本身只需要 Docker + gitlab-runner。

### 为什么用 docker executor 而非 shell

实测中，K8s 类型的 Linux runner 存在 pod 内 DNS 无法解析内网 GitLab 域名（`Could not resolve host`）的问题，导致 checkout 失败。普通的 docker executor runner（容器化但不在 K8s 里）没有这个问题。因此 `.gitlab-ci.yml` 的 `build:linux` 用 `tags: [linux, docker-exec]` 精确路由到 docker executor runner，避免被 K8s runner 抢活。

如果你有多个 Linux runner（如一个 K8s、一个 docker），需要给 docker executor 那个加 `docker-exec` tag 来区分：

```bash
# 通过 GitLab API 给 docker runner 加专属 tag
glab api --method PUT "runners/<id>" -f "tag_list=linux,docker,docker-exec"
```

### 注册并配置（docker executor）

```bash
# 安装 Docker（如尚未安装）
curl -fsSL https://get.docker.com | sh

# 安装 gitlab-runner
curl -L "https://packages.gitlab.com/install/repositories/runner/gitlab-runner/script.deb.sh" | sudo bash
sudo apt-get install -y gitlab-runner

sudo gitlab-runner register
#   URL:       你的 GitLab 实例地址
#   Token:     项目 Settings > CI/CD > Runners 里获取
#   Executor:  docker
#   Tags:      linux,docker,docker-exec
#   Default image: ubuntu:22.04
```

注册后编辑 `/etc/gitlab-runner/config.toml`：

```toml
[[runners]]
  executor = "docker"
  cache_dir = "/var/cache/gitlab"   # docker executor 的 host 侧缓存目录
  tags = ["linux", "docker", "docker-exec"]
  [runners.docker]
    image = "ubuntu:22.04"
    # 需要挂载缓存卷（见下文缓存说明）
    volumes = ["/var/cache/gitlab:/cache:rw", "/cache"]
```

重启：`sudo gitlab-runner restart`。

### Docker executor 的缓存说明

Docker executor 的缓存行为与 shell executor 不同：
- 每次 job 起一个全新容器，`target/` 等目录默认不持久化
- 缓存通过 GitLab 的 cache 机制（`cache:` 配置）在 job 间传递，存储在 runner 的 `cache_dir`
- 如果没有 shared cache server（S3/MinIO），缓存只在**同一个 runner 主机**本地有效——换主机或清缓存后首次冷启动
- 实测：同一 runner 第二次构建从 37 分钟降到 9.5 分钟，本地缓存有效

---

## 验证

三个 runner 注册并启动后，在 GitLab 项目 **Settings > CI/CD > Runners** 页面应看到三个绿色在线的 runner，分别带 `macos` / `windows` / `linux` tag。

打一个 tag（如 `v0.0.1-test`）触发流水线，应看到三个 `build:*` job 并行跑起来。首次构建各 30+ 分钟（冷编译 + 装工具链），第二次起因缓存命中大幅缩短。

---

## 故障排查

- **Linux job 报 `Could not resolve host: git.dslab.cc`**：job 被路由到了 K8s runner（pod 内 DNS 解析不到内网域名）。确认 `.gitlab-ci.yml` 的 `build:linux` 用 `tags: [linux, docker-exec]`，且只有 docker executor runner 带 `docker-exec` tag。
- **Linux job 报 `failed to spawn cmake: No such file or directory`**：`before_script` 的 apt 安装列表缺了 `cmake`。wasmtime 的 build script 需要 cmake。确认依赖列表包含 `clang cmake make llvm musl-tools curl ca-certificates binutils`。
- **每次都从零编译（macOS/Windows）**：GitLab runner 默认执行 `git clean -ffdx` 删掉 `target/`。`.gitlab-ci.yml` 全局设了 `GIT_CLEAN_FLAGS: none` 跳过此行为。如果仍从零编译，检查此变量是否被覆盖。
- **macOS/Windows 的 `zed` crate 每次都重编**：`zed/build.rs` 声明了 `cargo:rerun-if-changed=../../.git/logs/HEAD`，每次 `git fetch` 都追加新行 + 更新 mtime。`.gitlab-ci.yml` 在 script 开头用 `cp -p`（macOS）/ `Copy-Item` + 手动恢复 mtime（Windows）恢复上次保存的 `.git/logs/HEAD`，after_script 里再保存当前版本。首次运行后生效。
- **macOS rustup 报 TLS handshake / Connection reset**：runner 访问外网需要代理。在 runner 机器上配置 `HTTP_PROXY`/`HTTPS_PROXY` 环境变量（需对 gitlab-runner 服务生效，非仅交互式 shell），并预装 Rust 1.95.0 工具链 + `aarch64-apple-darwin` target。
- **Windows job 报「XXX is not set」后退出**：说明 `$env:CI` 没置空成功。确认 `.gitlab-ci.yml` 里 Windows job 的 script 是单行 `'$env:CI = $null; script/bundle-windows.ps1 ...'`（引号包裹整行，pwsh 语义）。
- **Windows job 报 `ParseException: UnexpectedToken`（三元运算符 `? :`）**：runner 用的是 Windows PowerShell 5.1，不支持 PS7 语法。安装 PowerShell 7（pwsh）并把 runner config.toml 的 `shell` 改成 `"pwsh"`。详见 `.gitlab/WINDOWS-SETUP.md`。
- **Windows job 报 `path too long`**：merman git 依赖的 fixture 文件名超长。启用 Windows 长路径：`New-ItemProperty HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem -Name LongPathsEnabled -Value 1 -Force` + `git config --system core.longpaths true`。
- **Windows job 报 `No spectre-mitigated libs were found`**：VS 2022 缺 Spectre 缓解库组件。用 VS Installer 补装 `Microsoft.VisualStudio.Component.VC.Tools.x86.x64.Spectre`。
- **Windows cache 报 `The filename, directory name, or volume label syntax is incorrect`**：cache key 含冒号（job 名 `build:windows`），Windows 不允许。`.gitlab-ci.yml` 用 `CI_JOB_NAME_SLUG` 替代 `CI_JOB_NAME` 自动转成 `build-windows`。
- **macOS「hdiutil」或「codesign」失败**：确认装了完整 Xcode Command Line Tools（`xcode-select -p` 应输出路径）。
- **Linux 找不到 musl-gcc 或链接失败**：确认装了 `musl-tools`（提供 `musl-gcc`）。
