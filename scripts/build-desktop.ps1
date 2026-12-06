# 构建 Live Stream Recorder Windows 安装包
# 前置：Rust (stable-x86_64-pc-windows-msvc) + Visual Studio Build Tools (C++ 工作负载)
# 用法：powershell -ExecutionPolicy Bypass -File scripts/build-desktop.ps1

$ErrorActionPreference = 'Stop'

# mesio 依赖 GitHub 上的 git 仓库；国内网络下让 cargo 走 git CLI，
# 这样 git 配置里的代理（http.https://github.com/.proxy）才会生效。
$env:CARGO_NET_GIT_FETCH_WITH_CLI = 'true'

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    # 根与 web 是独立包，根 build 不会装 web 依赖；显式分别安装，优先 npm ci。
    # 用 package-lock.json 是否存在判断是否可用 npm ci（干净检出应有 lock）。
    Write-Host '==> 安装根依赖' -ForegroundColor Cyan
    if (Test-Path 'package-lock.json') {
        npm ci
    } else {
        Write-Warning '缺少根 package-lock.json，回退 npm install（结果可能不可复现）'
        npm install
    }
    if ($LASTEXITCODE -ne 0) { throw '根依赖安装失败' }

    Write-Host '==> 安装 web 依赖' -ForegroundColor Cyan
    if (Test-Path 'web/package-lock.json') {
        npm ci --prefix web
    } else {
        Write-Warning '缺少 web/package-lock.json，回退 npm install --prefix web'
        npm install --prefix web
    }
    if ($LASTEXITCODE -ne 0) { throw 'web 依赖安装失败' }

    Write-Host '==> 构建前端 (web -> out)' -ForegroundColor Cyan
    npm run build
    if ($LASTEXITCODE -ne 0) { throw '前端构建失败' }

    Write-Host '==> 构建 Tauri 安装包' -ForegroundColor Cyan
    Push-Location (Join-Path $root 'tauri-app')
    try {
        # Tauri 独立 workspace，同样优先 npm ci。
        if (Test-Path 'package-lock.json') {
            npm ci
        } else {
            Write-Warning '缺少 tauri-app/package-lock.json，回退 npm install'
            npm install
        }
        if ($LASTEXITCODE -ne 0) { throw 'Tauri CLI 安装失败' }
        npm run tauri build
        if ($LASTEXITCODE -ne 0) { throw 'Tauri 构建失败' }
    }
    finally {
        Pop-Location
    }

    Write-Host '==> 产物' -ForegroundColor Green
    Get-ChildItem -Recurse -File (Join-Path $root 'tauri-app/src-tauri/target/release/bundle') -ErrorAction SilentlyContinue |
        Where-Object { $_.Extension -in '.exe', '.msi' } |
        Select-Object FullName, @{n = 'MB'; e = { [math]::Round($_.Length / 1MB, 1) } } |
        Format-Table -AutoSize

    # 解包门禁：许可材料必须真的在安装包里且可读，和 NOTICES.json 一致。
    # 只解包（msiexec /a 管理安装），不装到系统。失败即中止构建，不产出「缺许可」的包。
    # 两种格式都要真的解包核验：不能拿「配置里写了 resources」当 NSIS/MSI 的实包证据。
    $bundleDir = Join-Path $root 'tauri-app/src-tauri/target/release/bundle'
    $msi = Get-ChildItem -Recurse -File (Join-Path $bundleDir 'msi') -Filter *.msi -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    $nsis = Get-ChildItem -Recurse -File (Join-Path $bundleDir 'nsis') -Filter *.exe -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $msi) { throw '未找到 MSI 产物，无法做许可解包校验' }
    if (-not $nsis) { throw '未找到 NSIS 产物，无法做许可解包校验' }
    Write-Host '==> 解包门禁（许可材料：MSI）' -ForegroundColor Green
    & (Join-Path $root 'scripts/check-bundle-licenses.ps1') -MsiPath $msi.FullName
    if ($LASTEXITCODE -ne 0) { throw "MSI 许可材料校验失败（exit $LASTEXITCODE），构建不通过" }
    Write-Host '==> 解包门禁（许可材料：NSIS）' -ForegroundColor Green
    & (Join-Path $root 'scripts/check-bundle-licenses.ps1') -MsiPath $nsis.FullName
    if ($LASTEXITCODE -ne 0) { throw "NSIS 许可材料校验失败（exit $LASTEXITCODE），构建不通过" }
}
finally {
    Pop-Location
}
