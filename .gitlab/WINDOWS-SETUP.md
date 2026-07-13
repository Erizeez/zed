# Windows Runner 环境配置指南

为 GitLab CI 的 `build:windows` job 配置 Windows runner 环境。当前 runner（tag: `windows`）缺少构建依赖，需按本文安装。

> **背景**：本仓库是 Zed 编辑器 fork。Windows 构建脚本 `script/bundle-windows.ps1` 硬编码了以下工具的路径和版本，**必须精确匹配**，否则脚本找不到文件直接报错退出。

---

## 已安装的基础环境

Windows runner 已有以下（无需重复安装）：
- GitLab Runner（已注册，tag: `windows`，shell executor，PowerShell）
- Git
- 操作系统：Windows Server（amd64）

## 需要安装的依赖

### 1. Visual Studio 2022 Community（最关键）

**必须装 Community 版**，不能是 Build Tools 或 Professional/Enterprise——脚本第 43 行硬编码了路径：

```
C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\Tools\Launch-VsDevShell.ps1
```

**安装步骤**：

1. 下载 VS 2022 Community 安装器：
   ```powershell
   Invoke-WebRequest -Uri "https://aka.ms/vs/17/release/vs_community.exe" -OutFile "$env:TEMP\vs_community.exe"
   ```

2. 静默安装，勾选「C++ 桌面开发」工作负载：
   ```powershell
   & "$env:TEMP\vs_community.exe" --quiet --wait --norestart `
     --add Microsoft.VisualStudio.Workload.NativeDesktop `
     --add Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
     --add Microsoft.VisualStudio.Component.Windows11SDK.26100 `
     --includeRecommended
   ```

   这会同时装上 **MSVC 编译器**和 **Windows SDK 10.0.26100.0**（下面第 3 项一并解决）。

3. 安装耗时较长（20-40 分钟），完成后验证路径存在：
   ```powershell
   Test-Path "C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\Tools\Launch-VsDevShell.ps1"
   # 应输出 True
   ```

4. **必须额外安装 Spectre 缓解库**。Zed 依赖的 `msvc_spectre_libs` crate 需要它，否则编译报 `No spectre-mitigated libs were found` 而失败。

   命令行补装（管理员 PowerShell）：
   ```powershell
   & "$env:TEMP\vs_community.exe" --quiet --wait --norestart `
     --add Microsoft.VisualStudio.Component.VC.14.42.17.12.Spectre `
     --add Microsoft.VisualStudio.Component.VC.Tools.x86.x64.Spectre
   ```

   或通过 GUI：打开 **Visual Studio Installer** → 点「修改」→「单个组件」→ 勾选 **MSVC v143 - VS 2022 C++ x64/x86 Spectre-mitigated libs (Latest)** → 安装。

### 2. Inno Setup 6

脚本第 317 行硬编码了路径：

```
C:\Program Files (x86)\Inno Setup 6\ISCC.exe
```

**安装步骤**：

1. 下载 Inno Setup 6：
   ```powershell
   Invoke-WebRequest -Uri "https://files.jrsoftware.org/is/6/innosetup-6.4.3.exe" -OutFile "$env:TEMP\innosetup.exe"
   ```

2. 静默安装（装到默认路径）：
   ```powershell
   & "$env:TEMP\innosetup.exe" /VERYSILENT /CURRENTUSER
   ```

3. 验证：
   ```powershell
   Test-Path "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"
   # 应输出 True
   ```

### 3. Windows SDK 10.0.26100.0

脚本第 197 行引用 `makeAppx.exe`，硬编码了 SDK build 号：

```
C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\makeAppx.exe
```

**通常第 1 步装 VS 2022 时已包含此 SDK**（上面命令里的 `Microsoft.VisualStudio.Component.Windows11SDK.26100`）。验证：

```powershell
Test-Path "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\makeAppx.exe"
# 应输出 True
```

如果不存在，单独安装 Windows 11 SDK (10.0.26100.0)：
```powershell
& "$env:TEMP\vs_community.exe" --quiet --wait --norestart `
  --add Microsoft.VisualStudio.Component.Windows11SDK.26100
```

### 4. Rust（rustup）

```powershell
Invoke-WebRequest -Uri "https://win.rustup.rs/x86_64" -OutFile "$env:TEMP\rustup-init.exe"
& "$env:TEMP\rustup-init.exe" -y
```

工具链版本由仓库的 `rust-toolchain.toml` 锁定（1.95.0），无需手动指定。

验证：
```powershell
cargo --version
```

### 5. Node.js + npm

生成许可证文件需要 Node.js：

```powershell
Invoke-WebRequest -Uri "https://nodejs.org/dist/v20.20.0/node-v20.20.0-x64.msi" -OutFile "$env:TEMP\node.msi"
& "$env:TEMP\node.msi" /quiet
```

验证：
```powershell
node --version
npm --version
```

### 6. PowerShell 7（pwsh）—— 必须安装

Zed 的 `script/generate-licenses.ps1` 使用了三元运算符 `? :`，这是 **PowerShell 7 才有的语法**。Windows 自带的 Windows PowerShell 5.1 不支持，会报 `ParseException: UnexpectedToken`。

**安装 PowerShell 7：**

```powershell
Invoke-WebRequest -Uri "https://github.com/PowerShell/PowerShell/releases/download/v7.5.2/PowerShell-7.5.2-win-x64.msi" -OutFile "$env:TEMP\pwsh.msi"
& "$env:TEMP\pwsh.msi" /quiet ADD_EXPLORER_CONTEXT_MENU_OPEN_POWERSHELL=0 ENABLE_PSREMOTING=0 REGISTER_MANIFEST=0
```

验证：
```powershell
pwsh --version
# 应输出 PowerShell 7.5.2
```

### 7. 启用 Windows 长路径支持（LongPaths）—— 必须配置

Zed 的 git 依赖 `merman` 包含超长文件名的 fixture 文件，Windows 默认 260 字符路径限制会导致 git clone 失败（`path too long; class=Filesystem`）。必须在 runner 上启用长路径支持。

**以管理员 PowerShell 执行：**

```powershell
# 1. 启用注册表项 LongPathsEnabled
New-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem" `
  -Name "LongPathsEnabled" -Value 1 -PropertyType DWORD -Force

# 2. 让 git 使用长路径
git config --system core.longpaths true

# 3. 验证
(Get-ItemProperty "HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem").LongPathsEnabled
git config --system core.longpaths
# 应分别输出 1 和 true
```

### 8. 修改 GitLab Runner 使用 pwsh —— 必须配置

装完 pwsh 7 后，必须让 GitLab Runner 用 pwsh 而非默认的 Windows PowerShell 5.1。编辑 runner 的 `config.toml`（通常在 `E:\GitLab-Runner\config.toml` 或 `C:\GitLab-Runner\config.toml`）：

找到 `[[runners]]` 块下的 shell executor 配置，把 `shell` 改成 `pwsh`：

```toml
[[runners]]
  name = "ERIZ-SERVER-shell"
  executor = "shell"
  shell = "pwsh"          # ← 从默认的 "powershell" 改成 "pwsh"
  tags = ["windows", "shell"]
```

改完后重启 runner：
```powershell
cd C:\GitLab-Runner   # 或实际安装路径
.\gitlab-runner.exe restart
```

验证生效：重跑一次 job，日志开头应显示 `Using Shell (pwsh) executor`（而非 `powershell`）。

---

## 验证全部依赖

装完后跑这段一次性检查所有硬编码路径：

```powershell
$checks = @(
    @{ Name = "VS 2022 Community"; Path = "C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\Tools\Launch-VsDevShell.ps1" },
    @{ Name = "Inno Setup 6"; Path = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" },
    @{ Name = "Windows SDK makeAppx"; Path = "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\makeAppx.exe" }
)

foreach ($c in $checks) {
    $exists = Test-Path $c.Path
    $status = if ($exists) { "OK" } else { "MISSING" }
    Write-Host "[$status] $($c.Name): $($c.Path)"
}

Write-Host ""
Write-Host "工具检查:"
foreach ($cmd in @("cargo", "node", "npm", "git", "pwsh")) {
    $found = Get-Command $cmd -ErrorAction SilentlyContinue
    $status = if ($found) { "OK" } else { "MISSING" }
    Write-Host "[$status] ${cmd}: $(if ($found) { $found.Source } else { 'NOT FOUND' })"
}

Write-Host ""
Write-Host "Runner config shell 检查:"
$configPath = @("C:\GitLab-Runner\config.toml", "E:\GitLab-Runner\config.toml") | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($configPath) {
    $content = Get-Content $configPath -Raw
    if ($content -match 'shell\s*=\s*"pwsh"') {
        Write-Host "[OK] Runner 已配置使用 pwsh"
    } elseif ($content -match 'shell\s*=\s*"powershell"') {
        Write-Host "[NEEDS FIX] Runner 仍使用 powershell，需改成 pwsh"
    } else {
        Write-Host "[INFO] config.toml 在 $configPath，请确认 shell = `"pwsh`""
    }
} else {
    Write-Host "[WARN] 找不到 config.toml，请确认 gitlab-runner 安装路径"
}
```

全部 [OK] 即环境就绪。

---

## 装完后通知

环境配置完成后，通知主操作者——会在 GitLab 上重跑 `build:windows` job 验证。
