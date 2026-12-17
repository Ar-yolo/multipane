# 亚克力 A/B 度量：同一份二进制，靠环境变量 + 运行参数切三种配置。
#
#   渲染器            透明/亚克力     说明
#   winit-software    否              现状（不透明，软件渲染）
#   winit-femtovg     否              只换渲染器的代价
#   winit-femtovg     是              + DWM 系统背景（亚克力）
#
# 三组相减可以把"亚克力本身"和"被迫换 GPU 渲染器"两笔开销拆开 ——
# 这才是用户真正要的答案：亚克力其实很便宜，贵的是它要求 alpha 表面。
#
# 用法：powershell -ExecutionPolicy Bypass -File tools/measure-acrylic.ps1

param(
    [string]$Exe = 'target\release\multipane.exe',
    [int]$SettleSec = 6,
    [int]$Rounds = 4
)

function Measure-Picker {
    param([string]$Label, [string]$Backend, [string[]]$Extra)

    $env:SLINT_BACKEND = $Backend
    $log = Join-Path $env:TEMP "picker-$Label.txt"
    $argl = @('--picker') + $Extra
    $p = Start-Process -FilePath $Exe -ArgumentList $argl -PassThru -RedirectStandardOutput $log

    Start-Sleep -Seconds $SettleSec
    $p.Refresh()
    $cpu0 = $p.TotalProcessorTime.TotalMilliseconds

    $ws = @()
    $pv = @()
    for ($i = 0; $i -lt $Rounds; $i++) {
        Start-Sleep -Milliseconds 800
        $p.Refresh()
        $ws += $p.WorkingSet64 / 1MB
        $pv += $p.PrivateMemorySize64 / 1MB
    }

    $p.Refresh()
    $cpu1 = $p.TotalProcessorTime.TotalMilliseconds
    $idleCpu = ($cpu1 - $cpu0) / (800 * $Rounds) * 100

    $notes = @()
    if (Test-Path $log) { $notes = Get-Content $log -ErrorAction SilentlyContinue }
    Stop-Process -Id $p.Id -Force

    [pscustomobject]@{
        config      = $Label
        backend     = $Backend
        ws_mb       = [math]::Round(($ws | Measure-Object -Average).Average, 1)
        private_mb  = [math]::Round(($pv | Measure-Object -Average).Average, 1)
        idle_cpu    = [math]::Round($idleCpu, 2)
        acrylic     = ($notes | Where-Object { $_ -like '亚克力*' }) -join ' '
    }
}

if (-not (Test-Path $Exe)) { Write-Error "找不到可执行文件 $Exe"; exit 1 }

# 本机环境里 HTTP_PROXY / http_proxy 这类大小写重复的键会让 Start-Process 抛
# "已添加项"（它在内部重建一份大小写不敏感的字典）。清掉小写那份即可。
foreach ($k in @('http_proxy', 'https_proxy')) {
    if ((Test-Path "Env:$k") -and (Test-Path "Env:$($k.ToUpper())")) {
        Remove-Item "Env:$k" -ErrorAction SilentlyContinue
    }
}

$rows = @()
$rows += Measure-Picker -Label 'a-software-opaque' -Backend 'winit-software' -Extra @()
$rows += Measure-Picker -Label 'b-femtovg-opaque' -Backend 'winit-femtovg' -Extra @()
$rows += Measure-Picker -Label 'c-femtovg-acrylic' -Backend 'winit-femtovg' -Extra @('--acrylic')

$rows | Format-Table -AutoSize | Out-String | Write-Host

$base = $rows[0]
Write-Host ("换成 GPU 渲染器：  working set {0:+0.0;-0.0} MB，私有 {1:+0.0;-0.0} MB，空闲 CPU {2:+0.00;-0.00}%" -f `
    ($rows[1].ws_mb - $base.ws_mb), ($rows[1].private_mb - $base.private_mb), ($rows[1].idle_cpu - $base.idle_cpu))
Write-Host ("再叠加亚克力：      working set {0:+0.0;-0.0} MB，私有 {1:+0.0;-0.0} MB，空闲 CPU {2:+0.00;-0.00}%" -f `
    ($rows[2].ws_mb - $rows[1].ws_mb), ($rows[2].private_mb - $rows[1].private_mb), ($rows[2].idle_cpu - $rows[1].idle_cpu))
Write-Host ("相对现状合计：      working set {0:+0.0;-0.0} MB，私有 {1:+0.0;-0.0} MB，空闲 CPU {2:+0.00;-0.00}%" -f `
    ($rows[2].ws_mb - $base.ws_mb), ($rows[2].private_mb - $base.private_mb), ($rows[2].idle_cpu - $base.idle_cpu))
