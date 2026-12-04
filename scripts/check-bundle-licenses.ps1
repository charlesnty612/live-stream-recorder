<#
.SYNOPSIS
  解包门禁：校验安装包内确实带可读取的第三方许可材料，且与 NOTICES.json 一致。

.DESCRIPTION
  按包格式选择**不安装到系统**的解包方式：
    - MSI  : msiexec /a（管理安装到临时目录），不写注册表、不动已装程序；
    - NSIS : 7z x（7-Zip 直接展开安装包），完全不执行安装程序。
  两种方式都只读包体，不运行安装逻辑。

  解包后核对：ATTRIBUTION.md、LICENSE-APACHE-2.0.txt、LICENSE-MIT.txt、NOTICES.json
  都在且非空；NOTICES.json 列出的每个 licenseFiles 都能在包内读到；Apache 原文含官方锚点。

  退出码：0 = 通过；1 = 包不存在/解包失败/缺少解包工具；2 = 许可材料缺失或不一致。

.PARAMETER MsiPath
  兼容旧调用名。实际接受 .msi 或 .exe(NSIS)，按扩展名分派。
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$MsiPath,
    [string]$ExpectRelPath = 'licenses/rust-srec'
)
$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $MsiPath)) { Write-Host "包不存在：$MsiPath"; exit 1 }
$MsiPath = (Resolve-Path -LiteralPath $MsiPath).Path
$ext = [IO.Path]::GetExtension($MsiPath).ToLowerInvariant()
$work = Join-Path $env:TEMP ('mcode-bundle-lic-' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Path $work -Force | Out-Null

function Find-SevenZip {
    foreach ($p in @(
        (Join-Path $env:ProgramFiles '7-Zip/7z.exe'),
        (Join-Path ${env:ProgramFiles(x86)} '7-Zip/7z.exe')
    )) {
        if ($p -and (Test-Path -LiteralPath $p)) { return $p }
    }
    $cmd = Get-Command 7z.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

try {
    Write-Host '=== 解包门禁 ==='
    Write-Host "包      : $MsiPath"
    Write-Host "格式    : $ext"
    Write-Host "解包到  : $work"

    if ($ext -eq '.msi') {
        # 坑 1：不能用 $args —— 它是 PowerShell 自动变量，赋值会被忽略/覆盖，
        #       传进去的参数就不是我们想的那串，msiexec 报 1639（无效命令行参数）。
        # 坑 2：日志开关是 /l*v（小写 l），/L*v 在部分版本被拒。
        $log = Join-Path $work 'msiexec.log'
        $msiArgs = @('/a', ('"' + $MsiPath + '"'), '/qn', ('TARGETDIR="' + $work + '"'), '/l*v', ('"' + $log + '"'))
        $proc = Start-Process -FilePath 'msiexec.exe' -ArgumentList $msiArgs -Wait -PassThru -NoNewWindow
        if ($proc.ExitCode -ne 0) {
            Write-Host "msiexec 解包失败，退出码 $($proc.ExitCode)；日志：$log"
            exit 1
        }
    }
    elseif ($ext -eq '.exe') {
        $sevenZip = Find-SevenZip
        if (-not $sevenZip) {
            Write-Host 'FAIL 未找到 7z.exe，无法在不安装的前提下解包 NSIS；本格式保留缺口，不宣称已核验'
            exit 1
        }
        Write-Host "解包工具: $sevenZip"
        # 坑 3：Start-Process -ArgumentList 会把数组拼成一整串且**不自动加引号**，
        #       含空格的路径会被 7z 拆断，报「找不到路径」。
        #       必须自己给路径和 -o 值加引号。
        $zargs = @('x', '-y', ('-o"' + $work + '"'), ('"' + $MsiPath + '"'))
        $zp = Start-Process -FilePath $sevenZip -ArgumentList $zargs -Wait -PassThru -NoNewWindow
        if ($zp.ExitCode -ne 0) {
            Write-Host "7z 解包失败，退出码 $($zp.ExitCode)"
            exit 1
        }
    }
    else {
        Write-Host "FAIL 不识别的包格式：$ext（只支持 .msi / .exe）"
        exit 1
    }

    # 包内文件会铺在不同层级（MSI 在 PFiles/<产品>/，NSIS 在根），按目录名找而不是假定固定层级
    $dirName = Split-Path -Leaf $ExpectRelPath
    $licenseDir = Get-ChildItem -Path $work -Directory -Recurse -Filter $dirName -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if (-not $licenseDir) {
        Write-Host "FAIL 包内找不到目录：$dirName"
        Get-ChildItem -Path $work -Directory -Recurse | Select-Object -First 20 -ExpandProperty FullName
        exit 2
    }
    Write-Host "找到许可目录: $($licenseDir.FullName)"

    $must = @('ATTRIBUTION.md', 'LICENSE-APACHE-2.0.txt', 'LICENSE-MIT.txt', 'NOTICES.json')
    $failed = 0
    foreach ($f in $must) {
        $full = Join-Path $licenseDir.FullName $f
        if (-not (Test-Path -LiteralPath $full)) { Write-Host "FAIL 包内缺少 $f"; $failed++; continue }
        $len = (Get-Item -LiteralPath $full).Length
        if ($len -le 0) { Write-Host "FAIL 包内 $f 为空"; $failed++; continue }
        Write-Host "  OK $f ($len B)"
    }

    # 与清单一致：清单列出的每个许可文件都要在包内可读
    $manifestPath = Join-Path $licenseDir.FullName 'NOTICES.json'
    if (Test-Path -LiteralPath $manifestPath) {
        $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
        foreach ($c in $manifest.components) {
            foreach ($lf in $c.licenseFiles) {
                $full = Join-Path $licenseDir.FullName $lf
                if (-not (Test-Path -LiteralPath $full)) { Write-Host "FAIL 清单声明的 $lf 不在包内"; $failed++ }
                else { Write-Host "  清单一致 $lf" }
            }
        }
    }

    # 官方原文锚点（防止打包时被替换成自编文本）
    $apachePath = Join-Path $licenseDir.FullName 'LICENSE-APACHE-2.0.txt'
    if (Test-Path -LiteralPath $apachePath) {
        $apache = Get-Content -LiteralPath $apachePath -Raw -Encoding UTF8
        if ($apache -notmatch 'Apache License' -or $apache -notmatch 'Version 2\.0, January 2004') {
            Write-Host 'FAIL 包内 Apache-2.0 原文缺少官方标题锚点'; $failed++
        }
    }

    if ($failed -gt 0) { Write-Host "RESULT=FAIL 失败项 $failed"; exit 2 }
    Write-Host 'RESULT=PASS 包内许可材料齐全、可读、与清单一致'
    exit 0
}
finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
