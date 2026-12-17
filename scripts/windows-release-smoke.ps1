# k43：用打包內的 exe 做 headless e2e smoke。
# camd-replay（target/release，不進 zip）→ camd.exe（named pipe）→ camctl.exe status/list-segments
# → camui.exe --headless 截圖 → camctl.exe export --ipc → 打包內 ffprobe.exe 驗 h264/320x240。
param(
    [Parameter(Mandatory = $true)][string]$StageDir,
    [Parameter(Mandatory = $true)][string]$ReplayExe,
    [Parameter(Mandatory = $true)][string]$WorkDir
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$stage = (Resolve-Path $StageDir).Path
$replayExe = (Resolve-Path $ReplayExe).Path
$work = $WorkDir
$data = Join-Path $work "data"
$out = Join-Path $work "out"
$logs = Join-Path $work "logs"
foreach ($d in @($data, $out, $logs)) { New-Item -ItemType Directory -Force -Path $d | Out-Null }

$ffmpeg = Join-Path $stage "ffmpeg.exe"
$ffprobe = Join-Path $stage "ffprobe.exe"
$camd = Join-Path $stage "camd.exe"
$camctl = Join-Path $stage "camctl.exe"
$camui = Join-Path $stage "camui.exe"
foreach ($exe in @($ffmpeg, $ffprobe, $camd, $camctl, $camui, $replayExe)) {
    if (-not (Test-Path $exe)) { throw "缺少 exe：$exe" }
}

function Run-Checked {
    param([string]$What, [string]$Exe, [string[]]$Arguments)
    $lines = & $Exe @Arguments
    $code = $LASTEXITCODE
    if ($code -ne 0) {
        throw "$What 失敗（exit $code）：$($lines -join "`n")"
    }
    return ($lines -join "`n")
}

$replay = $null
$camdProc = $null
try {
    # 1) 用打包內的 ffmpeg.exe 產生 12 秒 320x240 25fps 2 秒 GOP 的 H.264。
    $h264 = Join-Path $work "source.h264"
    Run-Checked "ffmpeg 產生 H.264" $ffmpeg @(
        "-hide_banner", "-loglevel", "error", "-y",
        "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25",
        "-t", "12", "-c:v", "libx264", "-g", "50", "-bf", "0",
        "-pix_fmt", "yuv420p", "-f", "h264", $h264
    ) | Out-Null
    Write-Host "SMOKE: h264 generated $((Get-Item $h264).Length) bytes"

    # 2) camd-replay：真實時間送 RTP。
    $portFile = Join-Path $work "replay.port"
    $replay = Start-Process -FilePath $replayExe -PassThru -NoNewWindow `
        -ArgumentList @("--listen", "127.0.0.1:0", "--fps", "25", "--gop-ms", "1000", "--port-file", $portFile, "--h264", $h264) `
        -RedirectStandardOutput (Join-Path $logs "replay.out") -RedirectStandardError (Join-Path $logs "replay.log")
    $deadline = (Get-Date).AddSeconds(10)
    while ((Get-Date) -lt $deadline) {
        if ((Test-Path $portFile) -and ((Get-Item $portFile).Length -gt 0)) { break }
        Start-Sleep -Milliseconds 100
    }
    if (-not (Test-Path $portFile) -or ((Get-Item $portFile).Length -eq 0)) {
        throw "camd-replay 沒有寫出 port file；log: $(Get-Content (Join-Path $logs 'replay.log') -Raw -ErrorAction SilentlyContinue)"
    }
    Start-Sleep -Milliseconds 150
    $port = (Get-Content $portFile -Raw).Trim()
    $uri = "rtsp://127.0.0.1:$port/test.264"
    Write-Host "SMOKE: replay uri=$uri"

    # 3) camd（打包內 exe，自訂 pipe）。
    $pipe = "\\.\pipe\sviewcam-release-$PID-$([DateTime]::Now.Ticks)"
    $configFile = Join-Path $work "config.json"
    $camdProc = Start-Process -FilePath $camd -PassThru -NoNewWindow `
        -ArgumentList @("--dir", $data, "--socket", $pipe, "--uri", $uri, "--config-file", $configFile) `
        -RedirectStandardOutput (Join-Path $logs "camd.out") -RedirectStandardError (Join-Path $logs "camd.log")
    $deadline = (Get-Date).AddSeconds(20)
    $ready = $false
    while ((Get-Date) -lt $deadline) {
        $null = & $camctl @("status", "--json", "--socket", $pipe) 2>$null
        if ($LASTEXITCODE -eq 0) { $ready = $true; break }
        Start-Sleep -Milliseconds 200
    }
    if (-not $ready) {
        throw "camd 沒有在 20 秒內就緒；pipe=$pipe camd.log: $(Get-Content (Join-Path $logs 'camd.log') -Raw -ErrorAction SilentlyContinue)"
    }
    Write-Host "SMOKE: camd ready pipe=$pipe"

    # 4) 等至少 3 個閉合段。
    $segments = 0
    $deadline = (Get-Date).AddSeconds(30)
    while ((Get-Date) -lt $deadline) {
        $listedText = & $camctl @("list-segments", "--json", "--limit", "1000", "--socket", $pipe)
        if ($LASTEXITCODE -eq 0) {
            $listed = $listedText | ConvertFrom-Json
            $segments = @($listed.segments).Count
            if ($segments -ge 3) { break }
        }
        Start-Sleep -Milliseconds 500
    }
    if ($segments -lt 3) {
        throw "30 秒內未錄到 3 段（segments=$segments）；camd.log: $(Get-Content (Join-Path $logs 'camd.log') -Raw -ErrorAction SilentlyContinue)"
    }
    $listedText = Run-Checked "camctl list-segments" $camctl @("list-segments", "--json", "--limit", "1000", "--socket", $pipe)
    $listed = $listedText | ConvertFrom-Json
    foreach ($seg in @($listed.segments)) {
        if (-not ("$($seg.name)" -like "*.mkv")) { throw "segment name 不以 .mkv 結尾：$($seg.name)" }
    }
    $statusText = Run-Checked "camctl status" $camctl @("status", "--json", "--socket", $pipe)
    $status = $statusText | ConvertFrom-Json
    if (-not ($status.camd.pid -is [long] -or $status.camd.pid -is [int])) {
        throw "status 形狀不符：$statusText"
    }
    Write-Host "SMOKE: status=$(($statusText -replace '\s+', ' ').Substring(0, [Math]::Min(240, ($statusText -replace '\s+', ' ').Length)))"

    # 5) camui --headless 截圖（camd 用同目錄 ffmpeg.exe）。
    $snapshotPath = Join-Path $out "snapshot.jpg"
    $uiText = Run-Checked "camui --headless" $camui @(
        "--headless", "--socket", $pipe, "--output-dir", $out,
        "--output", $snapshotPath, "--force"
    )
    $ui = $uiText | ConvertFrom-Json
    if (-not $ui.ok) { throw "camui 失敗：$uiText" }
    if (-not (Test-Path $snapshotPath)) { throw "snapshot.jpg 不存在" }
    $snapBytes = (Get-Item $snapshotPath).Length
    if ($snapBytes -le 1000) { throw "snapshot 太小：$snapBytes" }

    # 6) camctl export --ipc。
    $exportPath = Join-Path $out "export.mp4"
    $exportText = Run-Checked "camctl export --ipc" $camctl @(
        "export", "--ipc", "--socket", $pipe, "--from", "-2s", "--to", "0",
        "--force", "--json", "-o", $exportPath
    )
    $export = $exportText | ConvertFrom-Json
    $hasMp4 = $false
    foreach ($o in @($export.outputs)) {
        if ("$($o.path)" -like "*export.mp4") { $hasMp4 = $true }
    }
    if (-not $hasMp4) { throw "export outputs 沒有 export.mp4：$exportText" }
    if (-not (Test-Path $exportPath)) { throw "export.mp4 不存在" }
    $exportBytes = (Get-Item $exportPath).Length
    if ($exportBytes -le 1000) { throw "export 太小：$exportBytes" }

    # 7) 打包內 ffprobe.exe 驗 h264/320x240。
    $probeText = Run-Checked "ffprobe" $ffprobe @(
        "-v", "error", "-select_streams", "v:0",
        "-show_entries", "stream=codec_name,width,height", "-of", "json", $exportPath
    )
    $probe = $probeText | ConvertFrom-Json
    $stream = @($probe.streams)[0]
    if ("$($stream.codec_name)" -ne "h264" -or $stream.width -ne 320 -or $stream.height -ne 240) {
        throw "ffprobe 不符：$probeText"
    }
    Write-Host "SMOKE: probe codec=$($stream.codec_name) $($stream.width)x$($stream.height)"

    Write-Host "WINDOWS_RELEASE_SMOKE_REPORT segments=$segments snapshot_bytes=$snapBytes export_bytes=$exportBytes pipe=$pipe"
    Write-Host "SMOKE_OK"
    exit 0
}
catch {
    Write-Error $_
    Write-Host "SMOKE_FAILED: $($_.Exception.Message)"
    exit 1
}
finally {
    foreach ($p in @($camdProc, $replay)) {
        if ($null -ne $p -and -not $p.HasExited) {
            Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
            try { $p.WaitForExit(3000) | Out-Null } catch {}
        }
    }
}
