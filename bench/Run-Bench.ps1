# Run-Bench.ps1
#
# Real-world replay-buffer comparison: VidyaClips vs OBS Studio, run against
# Fortnite on this machine.
#
# What it does, in one unattended run:
#   1. checks Fortnite is running and OBS/VidyaClips are not
#   2. temporarily enables the OBS websocket and backs up all touched config
#   3. runs a warmup period, then three capture phases (baseline / OBS / VidyaClips)
#   4. records Fortnite frame times with PresentMon during each phase
#   5. samples CPU + per-engine GPU usage of the game and the recorder at 1 Hz
#   6. measures replay-save latency (3 saves per recorder) and probes the clips
#   7. writes report.md and restores every config it touched
#
# Requirements:
#   * Fortnite in windowed fullscreen at 1920x1080, 120 fps cap, already in a
#     match / creative island (menus are capped at 60 fps and poison the data).
#   * OBS and VidyaClips closed.
#   * PresentMon.exe in the data root (see bench/README.md).
#
# Example:
#   powershell -NoProfile -ExecutionPolicy Bypass -File bench\Run-Bench.ps1
#
#   -Seconds 180        length of each measured phase
#   -WarmupSeconds 60   unrecorded warmup before phase 1
#   -Phases baseline,obs,vidyaclips

[CmdletBinding()]
param(
    [int]$Seconds = 180,
    [int]$WarmupSeconds = 60,
    [int]$BufferFillSeconds = 40,
    [string]$Root = 'F:\temp\opencode\vidyaclips-bench',
    [string[]]$Phases = @('baseline', 'obs', 'vidyaclips'),
    [int]$SaveCount = 3,
    [int]$SaveSpacingSeconds = 8,
    [switch]$SkipPresentMon,
    [switch]$KeepClips,
    [switch]$SelfTest
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

if ($SelfTest) {
    # Dry run: validate the OBS profile, the websocket save path and a real
    # VidyaClips save against the desktop. No game and no PresentMon needed.
    if (-not $PSBoundParameters.ContainsKey('Seconds')) { $Seconds = 15 }
    if (-not $PSBoundParameters.ContainsKey('WarmupSeconds')) { $WarmupSeconds = 0 }
    if (-not $PSBoundParameters.ContainsKey('BufferFillSeconds')) { $BufferFillSeconds = 15 }
    if (-not $PSBoundParameters.ContainsKey('Phases')) { $Phases = @('obs', 'vidyaclips') }
    if (-not $PSBoundParameters.ContainsKey('SaveCount')) { $SaveCount = 1 }
    $SkipPresentMon = $true
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$VidyaClipsExe = Join-Path $RepoRoot 'target\release\vidyaclips.exe'
$ObsExe = 'C:\Program Files\obs-studio\bin\64bit\obs64.exe'
$Ffprobe = 'C:\ffmpeg\ffprobe.exe'
$PresentMonExe = Join-Path $Root 'PresentMon.exe'

$AppDataObs = Join-Path $env:APPDATA 'obs-studio'
$ObsGlobalIni = Join-Path $AppDataObs 'global.ini'
$ObsWsConfig = Join-Path $AppDataObs 'plugin_config\obs-websocket\config.json'
$ObsLogsDir = Join-Path $AppDataObs 'logs'
$ObsProfile = 'vidyaclips_bench'
$ObsCollection = 'VidyaClips Bench'
$ObsOutDir = Join-Path $Root 'obs'

$VidyaClipsDir = Join-Path $env:APPDATA 'vidyaclips'
$VidyaClipsConfig = Join-Path $VidyaClipsDir 'config.toml'
$VidyaClipsLog = Join-Path $VidyaClipsDir 'vidyaclips.log'
$VidyaClipsOutDir = Join-Path $Root 'vidyaclips'

$FortniteExeName = 'FortniteClient-Win64-Shipping'
$FortniteConfig = Join-Path $env:LOCALAPPDATA 'FortniteGame\Saved\Config\WindowsClient\GameUserSettings.ini'

$PmDir = Join-Path $Root 'presentmon'
$SampleDir = Join-Path $Root 'sampling'
$LogDir = Join-Path $Root 'logs'
$BackupDir = Join-Path $Root ('backup\' + (Get-Date -Format 'yyyyMMdd-HHmmss'))

foreach ($d in @($Root, $PmDir, $SampleDir, $LogDir, $ObsOutDir, $VidyaClipsOutDir, $BackupDir)) {
    New-Item -ItemType Directory -Force -Path $d | Out-Null
}

# ---------------------------------------------------------------------------
# small helpers
# ---------------------------------------------------------------------------

function Write-Utf8NoBom {
    param([string]$Path, [string]$Text)
    $dir = Split-Path -Parent $Path
    if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [System.IO.File]::WriteAllText($Path, $Text, [System.Text.UTF8Encoding]::new($false))
}

function Get-ProcessOrNull([int]$Id) {
    Get-Process -Id $Id -ErrorAction SilentlyContinue | Select-Object -First 1
}

function Get-NewestObsLog {
    Get-ChildItem $ObsLogsDir -Filter '*.txt' -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
}

function Send-HotkeyVidyaClips {
    Add-Type -Name U32 -Namespace Bench -MemberDefinition @'
[DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, System.UIntPtr dwExtraInfo);
'@ -ErrorAction SilentlyContinue
    [Bench.U32]::keybd_event(0x11, 0, 0, [UIntPtr]::Zero)   # Ctrl down
    [Bench.U32]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)   # Alt down
    [Bench.U32]::keybd_event(0x79, 0, 0, [UIntPtr]::Zero)   # F10 down
    Start-Sleep -Milliseconds 40
    [Bench.U32]::keybd_event(0x79, 0, 2, [UIntPtr]::Zero)   # F10 up
    [Bench.U32]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)   # Alt up
    [Bench.U32]::keybd_event(0x11, 0, 2, [UIntPtr]::Zero)   # Ctrl up
}

# ---------------------------------------------------------------------------
# websocket client (obs-websocket 5)
# ---------------------------------------------------------------------------

function Receive-WsMessage {
    param($Ws, [int]$TimeoutMs = 10000)
    $buf = New-Object byte[] 65536
    $sb = New-Object System.Text.StringBuilder
    $cts = New-Object System.Threading.CancellationTokenSource
    $cts.CancelAfter($TimeoutMs)
    try {
        while ($true) {
            $seg = [System.ArraySegment[byte]]::new($buf)
            $task = $Ws.ReceiveAsync($seg, $cts.Token)
            if (-not $task.Wait($TimeoutMs)) { return $null }
            $res = $task.Result
            if ($res.MessageType -eq [System.Net.WebSockets.WebSocketMessageType]::Close) { return $null }
            [void]$sb.Append([System.Text.Encoding]::UTF8.GetString($buf, 0, $res.Count))
            if ($res.EndOfMessage) { break }
        }
        return ($sb.ToString() | ConvertFrom-Json)
    } catch {
        return $null
    } finally {
        $cts.Dispose()
    }
}

function Send-WsMessage {
    param($Ws, $Object)
    $json = $Object | ConvertTo-Json -Compress -Depth 12
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($json)
    $seg = [System.ArraySegment[byte]]::new($bytes)
    $task = $Ws.SendAsync($seg, [System.Net.WebSockets.WebSocketMessageType]::Text, $true, [System.Threading.CancellationToken]::None)
    if (-not $task.Wait(5000)) { throw 'websocket send timed out' }
}

function Connect-ObsWebSocket {
    param([int]$TimeoutSec = 90)
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $lastErr = $null
    while ((Get-Date) -lt $deadline) {
        $ws = $null
        try {
            $ws = [System.Net.WebSockets.ClientWebSocket]::new()
            $task = $ws.ConnectAsync([Uri]'ws://127.0.0.1:4455', [System.Threading.CancellationToken]::None)
            if (-not $task.Wait(3000)) { throw 'connect timeout' }
            if ($ws.State -ne [System.Net.WebSockets.WebSocketState]::Open) { throw "state $($ws.State)" }
            $hello = Receive-WsMessage $ws 10000
            if (-not $hello -or $hello.op -ne 0) { throw 'no hello' }
            if ($hello.d.authentication) { throw 'websocket wants authentication (auth_required should be false)' }
            Send-WsMessage $ws @{ op = 1; d = @{ rpcVersion = 1; eventSubscriptions = 2047 } }
            $identified = $false
            for ($i = 0; $i -lt 6 -and -not $identified; $i++) {
                $msg = Receive-WsMessage $ws 5000
                if ($msg -and $msg.op -eq 2) { $identified = $true }
            }
            if (-not $identified) { throw 'identify failed' }
            return $ws
        } catch {
            $lastErr = $_.Exception.Message
            if ($ws) { try { $ws.Dispose() } catch {} }
            Start-Sleep -Milliseconds 500
        }
    }
    throw "could not connect to the OBS websocket: $lastErr"
}

function Invoke-ObsRequest {
    param($Ws, [string]$Type, $Data = $null)
    $rid = [guid]::NewGuid().ToString()
    $payload = @{ op = 6; d = @{ requestType = $Type; requestId = $rid } }
    if ($null -ne $Data) { $payload.d.requestData = $Data }
    Send-WsMessage $Ws $payload
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline) {
        $msg = Receive-WsMessage $Ws 5000
        if (-not $msg) { continue }
        if ($msg.op -eq 7 -and $msg.d.requestId -eq $rid) { return $msg.d }
    }
    throw "OBS request '$Type' timed out"
}

function Wait-ObsReplayActive {
    param($Ws, [int]$TimeoutSec = 90)
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        $resp = Invoke-ObsRequest $Ws 'GetReplayBufferStatus'
        if ($resp.requestStatus.result -and $resp.responseData.outputActive) { return }
        Start-Sleep -Milliseconds 500
    }
    throw 'OBS replay buffer never became active'
}

function Save-ObsReplay {
    param($Ws)
    $rid = [guid]::NewGuid().ToString()
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Send-WsMessage $Ws @{ op = 6; d = @{ requestType = 'SaveReplayBuffer'; requestId = $rid } }
    $deadline = (Get-Date).AddSeconds(90)
    while ((Get-Date) -lt $deadline) {
        $msg = Receive-WsMessage $Ws 10000
        if (-not $msg) { continue }
        if ($msg.op -eq 7 -and $msg.d.requestId -eq $rid) {
            if (-not $msg.d.requestStatus.result) {
                throw "OBS rejected SaveReplayBuffer: $($msg.d.requestStatus.comment)"
            }
        }
        if ($msg.op -eq 5 -and $msg.d.eventType -eq 'ReplayBufferSaved') {
            $sw.Stop()
            return [pscustomobject]@{
                ms   = [math]::Round($sw.Elapsed.TotalMilliseconds, 1)
                path = $msg.d.eventData.savedReplayPath
            }
        }
    }
    throw 'timed out waiting for ReplayBufferSaved'
}

function Test-ObsEncoderLog {
    param([string]$LogPath, [int]$ExpectBitrate, [int]$ExpectKeyint)
    if (-not $LogPath) { throw 'OBS log file not found' }
    $lines = Get-Content $LogPath
    $idx = -1
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match "texture-amf-h265.*settings:") { $idx = $i }
    }
    if ($idx -lt 0) {
        $tail = ($lines | Select-Object -Last 30) -join "`n"
        throw "OBS never initialised the HEVC encoder. Log tail:`n$tail"
    }
    $rate = $null; $bitrate = $null; $keyint = $null
    $end = [Math]::Min($idx + 25, $lines.Count - 1)
    foreach ($l in $lines[$idx..$end]) {
        if ($l -match 'rate_control:\s+(\S+)') { $rate = $Matches[1] }
        elseif ($l -match 'bitrate:\s+(\d+)') { $bitrate = [int]$Matches[1] }
        elseif ($l -match 'keyint:\s+(\d+)') { $keyint = [int]$Matches[1] }
    }
    if ($rate -ne 'CBR' -or $bitrate -ne $ExpectBitrate -or $keyint -ne $ExpectKeyint) {
        throw "OBS encoder settings are wrong: rate_control=$rate bitrate=$bitrate keyint=$keyint (expected CBR/$ExpectBitrate/$ExpectKeyint). The profile was not applied."
    }
    return [pscustomobject]@{ rate_control = $rate; bitrate = $bitrate; keyint = $keyint }
}

# ---------------------------------------------------------------------------
# performance sampler: 1 Hz GPU engine utilisation + CPU totals per process
# ---------------------------------------------------------------------------

function Start-Sampling {
    param(
        [string]$OutCsv,
        [int]$Seconds,
        [int[]]$ProcessIds
    )
    $ProcessIds = @($ProcessIds | Sort-Object -Unique)
    $names = @{}
    $startCpu = @{}
    $startWs = @{}
    foreach ($id in $ProcessIds) {
        $p = Get-ProcessOrNull $id
        if ($p) {
            $names[$id] = $p.ProcessName
            $startCpu[$id] = $p.TotalProcessorTime.TotalSeconds
            $startWs[$id] = $p.WorkingSet64
        } else {
            $names[$id] = "pid $id"
        }
    }

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $counter = Get-Counter '\GPU Engine(*)\Utilization Percentage' -SampleInterval 1 -MaxSamples $Seconds
    $sw.Stop()
    $wall = $sw.Elapsed.TotalSeconds

    $samples = @($counter)
    $rows = New-Object System.Collections.Generic.List[object]
    $index = 0
    foreach ($sample in $samples) {
        $index++
        $per = @{}
        foreach ($cs in $sample.CounterSamples) {
            if ($cs.InstanceName -notmatch '^pid_(\d+)_') { continue }
            $pidValue = [int]$Matches[1]
            if ($ProcessIds -notcontains $pidValue) { continue }
            $engine = if ($cs.InstanceName -match 'engtype_([^_]+)$') { $Matches[1] } else { 'other' }
            if (-not $per.ContainsKey($pidValue)) { $per[$pidValue] = @{} }
            if (-not $per[$pidValue].ContainsKey($engine)) { $per[$pidValue][$engine] = 0.0 }
            $per[$pidValue][$engine] += [double]$cs.CookedValue
        }
        foreach ($id in $ProcessIds) {
            if (-not $per.ContainsKey($id)) { continue }
            foreach ($engine in $per[$id].Keys) {
                $rows.Add([pscustomobject]@{
                    second = $index
                    pid    = $id
                    engine = $engine
                    pct    = [math]::Round($per[$id][$engine], 2)
                })
            }
        }
    }
    $rows | Export-Csv -NoTypeInformation -Path $OutCsv

    $processes = @()
    foreach ($id in $ProcessIds) {
        $p = Get-ProcessOrNull $id
        $cpu = $null
        $peakWs = $null
        if ($p -and $startCpu.ContainsKey($id)) {
            $cpu = [math]::Round((($p.TotalProcessorTime.TotalSeconds - $startCpu[$id]) / $wall) * 100, 2)
            try { $p.Refresh(); $peakWs = [math]::Round([math]::Max($p.PeakWorkingSet64, $startWs[$id]) / 1MB, 1) } catch {}
        }
        $engineStats = @()
        $grouped = $rows | Where-Object { $_.pid -eq $id } | Group-Object engine
        foreach ($g in $grouped) {
            $values = $g.Group | ForEach-Object { $_.pct }
            $engineStats += [pscustomobject]@{
                engine = $g.Name
                avg    = [math]::Round(($values | Measure-Object -Average).Average, 2)
                peak   = [math]::Round(($values | Measure-Object -Maximum).Maximum, 2)
            }
        }
        $processes += [pscustomobject]@{
            pid         = $id
            name        = $names[$id]
            cpu_pct_core = $cpu
            peak_ws_mb  = $peakWs
            gpu         = $engineStats
        }
    }

    $summary = [pscustomobject]@{
        seconds   = $samples.Count
        wall_secs = [math]::Round($wall, 1)
        csv       = $OutCsv
        processes = $processes
    }
    return $summary
}

# ---------------------------------------------------------------------------
# PresentMon analysis
# ---------------------------------------------------------------------------

function Get-PresentMonStats {
    param([string]$CsvPath, [int]$ProcessId, [string]$PhaseName)
    if (-not (Test-Path $CsvPath)) { return $null }
    $rows = Import-Csv $CsvPath
    $frames = New-Object System.Collections.Generic.List[double]
    $all = 0
    $skippedWarmup = 0
    foreach ($r in $rows) {
        if ($r.ProcessID -ne "$ProcessId") { continue }
        $all++
        if (-not $r.MsBetweenPresents -or $r.MsBetweenPresents -eq 'NA') { continue }
        $ms = [double]$r.MsBetweenPresents
        if ($ms -le 0) { continue }
        $t = 0.0
        try { $t = [double]$r.TimeInMs } catch { continue }
        if ($t -lt 5) { $skippedWarmup++; continue }
        $frames.Add($ms)
    }
    $n = $frames.Count
    if ($n -lt 100) {
        return [pscustomobject]@{
            phase = $PhaseName
            error = "only $n usable Fortnite frames (rows matching pid: $all)"
            csv   = $CsvPath
        }
    }
    $sorted = $frames.ToArray()
    [array]::Sort($sorted)
    $sum = 0.0
    foreach ($v in $sorted) { $sum += $v }
    $mean = $sum / $n
    $pct = {
        param([double]$p)
        $i = [int][Math]::Floor(($n - 1) * $p)
        return $sorted[$i]
    }
    $n1 = [Math]::Max(1, [int][Math]::Floor($n * 0.01))
    $n01 = [Math]::Max(1, [int][Math]::Floor($n * 0.001))
    $worst1 = 0.0
    for ($i = $n - $n1; $i -lt $n; $i++) { $worst1 += $sorted[$i] }
    $worst01 = 0.0
    for ($i = $n - $n01; $i -lt $n; $i++) { $worst01 += $sorted[$i] }
    return [pscustomobject]@{
        phase     = $PhaseName
        frames    = $n
        duration  = [math]::Round(($sum / 1000), 1)
        avg_fps   = [math]::Round(1000 / $mean, 2)
        low1_fps  = [math]::Round(1000 / ($worst1 / $n1), 2)
        low01_fps = [math]::Round(1000 / ($worst01 / $n01), 2)
        p50_ms    = [math]::Round((& $pct 0.5), 2)
        p95_ms    = [math]::Round((& $pct 0.95), 2)
        p99_ms    = [math]::Round((& $pct 0.99), 2)
        max_ms    = [math]::Round($sorted[$n - 1], 2)
        skipped_warmup_frames = $skippedWarmup
        csv       = $CsvPath
    }
}

function Get-MediaInfo {
    param([string]$Path)
    if (-not $Path -or -not (Test-Path $Path)) { return $null }
    $json = & $Ffprobe -v error -show_entries format=duration,size,bit_rate -show_entries stream=codec_name,width,height,avg_frame_rate,nb_frames -of json -- $Path 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $json) { return $null }
    try { return (($json -join "`n") | ConvertFrom-Json) } catch { return $null }
}

# ---------------------------------------------------------------------------
# preflight
# ---------------------------------------------------------------------------

Write-Host ''
Write-Host '=== VidyaClips vs OBS replay-buffer benchmark ===' -ForegroundColor Cyan
if ($SelfTest) {
    Write-Host 'SELF-TEST: no game, no PresentMon; validates both recorders on the desktop.' -ForegroundColor Yellow
}
Write-Host "Phases: $($Phases -join ' -> ')  |  $Seconds s each  |  warmup $WarmupSeconds s" -ForegroundColor Cyan

foreach ($required in @($VidyaClipsExe, $ObsExe, $Ffprobe)) {
    if (-not (Test-Path $required)) { throw "missing required file: $required" }
}

$fortnitePid = 0
if (-not $SelfTest) {
    $fortnite = Get-Process -Name $FortniteExeName -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $fortnite) {
        throw "Fortnite is not running ($FortniteExeName.exe). Start it, get into actual gameplay, then run this again."
    }
    $fortnitePid = $fortnite.Id
    Write-Host "Fortnite: pid $fortnitePid"
}

$runningObs = Get-Process -Name obs64 -ErrorAction SilentlyContinue
if ($runningObs) { throw 'OBS is already running. Close it so the benchmark controls it.' }
$runningVidyaClips = Get-Process -Name vidyaclips -ErrorAction SilentlyContinue
if ($runningVidyaClips) { throw 'VidyaClips is already running. Close it so the benchmark controls it.' }

if (-not $SelfTest -and (Test-Path $FortniteConfig)) {
    $cfg = Get-Content $FortniteConfig
    $fs = ($cfg | Select-String '^PreferredFullscreenMode=(\d+)').Matches.Groups[1].Value
    $cap = ($cfg | Select-String '^FrameRateLimit=([\d.]+)').Matches.Groups[1].Value
    $sx = ($cfg | Select-String '^ResolutionSizeX=(\d+)').Matches.Groups[1].Value
    $sy = ($cfg | Select-String '^ResolutionSizeY=(\d+)').Matches.Groups[1].Value
    Write-Host "Fortnite settings: fullscreenMode=$fs (1 = windowed fullscreen), ${sx}x${sy}, cap=$cap fps"
    if ($fs -ne '1') { Write-Warning 'Fortnite is not in windowed fullscreen; desktop duplication and OBS display capture may behave differently.' }
    if ([double]$cap -lt 100) { Write-Warning "Fortnite fps cap is $cap; a 120 fps cap is expected for this comparison." }
}

if (-not $SkipPresentMon -and -not (Test-Path $PresentMonExe)) {
    throw "PresentMon.exe not found at $PresentMonExe (see bench/README.md)."
}

$free = (Get-PSDrive -Name (Split-Path -Qualifier $Root).TrimEnd(':') -ErrorAction SilentlyContinue)
if ($free -and $free.Free -lt 3GB) { Write-Warning "Only $([math]::Round($free.Free/1GB,1)) GB free on $($free.Name):; 30 s clips are ~110 MB each." }

# Preflight PresentMon (also proves ETW capture works for Fortnite).
$script:presentMonFrames = 0
if (-not $SkipPresentMon) {
    $probeCsv = Join-Path $PmDir 'preflight.csv'
    Remove-Item $probeCsv -ErrorAction SilentlyContinue
    Write-Host 'PresentMon preflight (5 s)...'
    $pmArgs = @('--process_id', "$fortnitePid", '--timed', '5', '--terminate_after_timed', '--exclude_dropped', '--no_console_stats', '--stop_existing_session', '--output_file', $probeCsv)
    $probe = Start-Process -FilePath $PresentMonExe -ArgumentList $pmArgs -PassThru -WindowStyle Hidden -RedirectStandardOutput (Join-Path $LogDir 'pm-preflight.out') -RedirectStandardError (Join-Path $LogDir 'pm-preflight.err')
    if (-not $probe.WaitForExit(30000)) { $probe.Kill() }
    if (Test-Path $probeCsv) {
        $script:presentMonFrames = @(Import-Csv $probeCsv | Where-Object { $_.ProcessID -eq "$fortnitePid" -and $_.MsBetweenPresents -ne 'NA' }).Count
    }
    Write-Host "PresentMon preflight frames: $script:presentMonFrames"
    if ($script:presentMonFrames -lt 10) {
        $err = Get-Content (Join-Path $LogDir 'pm-preflight.err') -ErrorAction SilentlyContinue
        throw "PresentMon captured no Fortnite frames. Re-run this script from an elevated PowerShell (PresentMon needs it to query the game process). Error output: $($err -join ' ')"
    }
}

# ---------------------------------------------------------------------------
# backups
# ---------------------------------------------------------------------------

$backup = @{}
foreach ($name in @('global', 'websocket', 'vidyaclips')) {
    $backup[$name] = @{ path = $null; existed = $false; copy = $null }
}
$backup.global.path = $ObsGlobalIni
$backup.websocket.path = $ObsWsConfig
$backup.vidyaclips.path = $VidyaClipsConfig
if (Test-Path $ObsGlobalIni) {
    $backup.global.existed = $true
    $backup.global.copy = Join-Path $BackupDir 'obs-global.ini'
    Copy-Item $ObsGlobalIni $backup.global.copy -Force
}
if (Test-Path $ObsWsConfig) {
    $backup.websocket.existed = $true
    $backup.websocket.copy = Join-Path $BackupDir 'obs-websocket-config.json'
    Copy-Item $ObsWsConfig $backup.websocket.copy -Force
}
if (Test-Path $VidyaClipsConfig) {
    $backup.vidyaclips.existed = $true
    $backup.vidyaclips.copy = Join-Path $BackupDir 'vidyaclips-config.toml'
    Copy-Item $VidyaClipsConfig $backup.vidyaclips.copy -Force
}

try {
    # OBS profile + minimal scene collection (additive; touches nothing else).
    & (Join-Path $PSScriptRoot 'Prepare-Obs.ps1') -ObsOutDir $ObsOutDir | Out-Null

    # Enable the OBS websocket for automated control.
if ($backup.websocket.existed) {
    $wsCfg = Get-Content $ObsWsConfig -Raw | ConvertFrom-Json
    $wsCfg.server_enabled = $true
    $wsCfg.auth_required = $false
    $wsCfg.server_port = 4455
    Write-Utf8NoBom -Path $ObsWsConfig -Text ($wsCfg | ConvertTo-Json -Depth 5)
} else {
    Write-Utf8NoBom -Path $ObsWsConfig -Text (@{ server_enabled = $true; auth_required = $false; server_port = 4455; alerts_enabled = $false; first_load = $false } | ConvertTo-Json)
}

# VidyaClips config for the benchmark (CBR to match OBS, same buffer length).
$benchToml = @"
clip_secs = 30.0
short_clip_secs = 15.0
codec = "hevc"
fps = 120
bitrate_mbps = 30.0
rate_control = "cbr"
quality = 70
width = 1920
height = 1080
monitor = "primary"
capture = "auto"
audio_game = true
audio_mic = false
game_gain = 1.0
mic_gain = 1.0
audio_kbps = 192
out_dir = "$($VidyaClipsOutDir -replace '\\','/')"
hotkey_save = "Ctrl+Alt+F10"
hotkey_short = "Ctrl+Alt+F9"
autostart = true
"@
Write-Utf8NoBom -Path $VidyaClipsConfig -Text $benchToml

# Fresh outputs for this run (only inside our own directories).
foreach ($dir in @($ObsOutDir, $VidyaClipsOutDir, $PmDir, $SampleDir)) {
    Get-ChildItem $dir -File -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
}

# ---------------------------------------------------------------------------
# phase runner
# ---------------------------------------------------------------------------

$results = [ordered]@{}
$phaseErrors = @{}
$obsProc = $null
$appProc = $null
$obsWs = $null

function Invoke-PhaseCapture {
    param([string]$Phase, [int[]]$RecorderPids)
    $pmCsv = Join-Path $PmDir "$Phase.csv"
    Remove-Item $pmCsv -ErrorAction SilentlyContinue
    $pm = $null
    if (-not $SkipPresentMon) {
        $pmArgs = @('--process_id', "$fortnitePid", '--timed', "$Seconds", '--terminate_after_timed', '--exclude_dropped', '--no_console_stats', '--stop_existing_session', '--output_file', $pmCsv)
        $pm = Start-Process -FilePath $PresentMonExe -ArgumentList $pmArgs -PassThru -WindowStyle Hidden -RedirectStandardOutput (Join-Path $LogDir "pm-$Phase.out") -RedirectStandardError (Join-Path $LogDir "pm-$Phase.err")
    }
    $pids = @($fortnitePid) + $RecorderPids
    Write-Host "  sampling $Seconds s (pids: $($pids -join ', '))..." -ForegroundColor DarkGray
    $sampling = Start-Sampling -OutCsv (Join-Path $SampleDir "$Phase.csv") -Seconds $Seconds -ProcessIds $pids
    if ($pm) {
        if (-not $pm.WaitForExit(30000)) { $pm.Kill() }
    }
    return $sampling
}

if ($WarmupSeconds -gt 0) {
        Write-Host ''
        Write-Host "WARMUP: stay in gameplay for $WarmupSeconds s. Do not open menus." -ForegroundColor Yellow
        for ($left = $WarmupSeconds; $left -gt 0; $left -= 10) {
            Write-Host ("  {0,3} s left" -f $left) -ForegroundColor DarkGray
            Start-Sleep -Seconds ([Math]::Min(10, $left))
        }
    }

    foreach ($phase in $Phases) {
        Write-Host ''
        Write-Host "=== Phase: $phase ===" -ForegroundColor Cyan
        $stage = [ordered]@{ phase = $phase; error = $null; presentmon = $null; sampling = $null; saves = @(); clips = @(); extra = @{} }
        $obsProc = $null
        $appProc = $null
        $obsWs = $null
        try {
            $recorderPids = @()
            if ($phase -eq 'obs') {
                $obsArgs = @(
                    '--profile', $ObsProfile,
                    '--collection', ('"' + $ObsCollection + '"'),
                    '--startreplaybuffer',
                    '--minimize-to-tray',
                    '--disable-shutdown-check'
                )
                Write-Host '  starting OBS...'
                $obsProc = Start-Process -FilePath $ObsExe -WorkingDirectory (Split-Path -Parent $ObsExe) -ArgumentList $obsArgs -PassThru
                $recorderPids = @($obsProc.Id)
                $obsWs = Connect-ObsWebSocket -TimeoutSec 120
                Wait-ObsReplayActive $obsWs 120
                $logFile = Get-NewestObsLog
                if (-not $logFile) { throw 'OBS log not found' }
                $enc = Test-ObsEncoderLog -LogPath $logFile.FullName -ExpectBitrate 30000 -ExpectKeyint 120
                $stage.extra['encoder'] = $enc
                $stage.extra['obs_log'] = $logFile.FullName
                Write-Host "  OBS replay buffer active (HEVC CBR $($enc.bitrate) kbps, keyint $($enc.keyint)); filling $BufferFillSeconds s..."
                Start-Sleep -Seconds $BufferFillSeconds
            } elseif ($phase -eq 'vidyaclips') {
                $logStart = 0
                if (Test-Path $VidyaClipsLog) { $logStart = (Get-Content $VidyaClipsLog).Count }
                Write-Host '  starting VidyaClips...'
                $appProc = Start-Process -FilePath $VidyaClipsExe -PassThru
                $recorderPids = @($appProc.Id)
                $deadline = (Get-Date).AddSeconds(40)
                $started = $false
                while ((Get-Date) -lt $deadline -and -not $started) {
                    Start-Sleep -Milliseconds 500
                    if (-not (Test-Path $VidyaClipsLog)) { continue }
                    $lines = @(Get-Content $VidyaClipsLog)
                    $new = if ($lines.Count -gt $logStart) { $lines[$logStart..($lines.Count - 1)] } else { @() }
                    if ($new -match 'recording started') { $started = $true }
                }
                if (-not $started) {
                    $tail = (Get-Content $VidyaClipsLog | Select-Object -Last 15) -join "`n"
                    throw "VidyaClips never started recording. Log tail:`n$tail"
                }
                $allLines = @(Get-Content $VidyaClipsLog)
                $new = if ($allLines.Count -gt $logStart) { $allLines[$logStart..($allLines.Count - 1)] } else { @() }
                $backendLine = $new | Select-String 'capture backend: (.+)' | Select-Object -Last 1
                $backend = if ($backendLine) { $backendLine.Matches.Groups[1].Value } else { 'unknown' }
                $stage.extra['backend'] = $backend
                if ($backend -notmatch 'desktop duplication') {
                    Write-Warning "VidyaClips is using '$backend' instead of desktop duplication; clips will show the WGC border."
                }
                Write-Host "  VidyaClips recording ($backend); filling $BufferFillSeconds s..."
                Start-Sleep -Seconds $BufferFillSeconds
            } elseif ($phase -ne 'baseline') {
                throw "unknown phase '$phase'"
            }

            $sampling = Invoke-PhaseCapture -Phase $phase -RecorderPids $recorderPids
            $stage.sampling = $sampling

            if (-not $SkipPresentMon) {
                $stage.presentmon = Get-PresentMonStats -CsvPath (Join-Path $PmDir "$phase.csv") -ProcessId $fortnitePid -PhaseName $phase
            }

            if ($phase -eq 'obs' -and $obsWs) {
                Write-Host '  measuring OBS replay saves...'
                for ($i = 1; $i -le $SaveCount; $i++) {
                    $save = Save-ObsReplay $obsWs
                    Write-Host ("    save {0}: {1} ms -> {2}" -f $i, $save.ms, $save.path)
                    $stage.saves += $save
                    if ($i -lt $SaveCount) { Start-Sleep -Seconds $SaveSpacingSeconds }
                }
            } elseif ($phase -eq 'vidyaclips' -and $appProc) {
                Write-Host '  measuring VidyaClips replay saves...'
                for ($i = 1; $i -le $SaveCount; $i++) {
                    $before = if (Test-Path $VidyaClipsLog) { (Get-Content $VidyaClipsLog).Count } else { 0 }
                    Send-HotkeyVidyaClips
                    $deadline = (Get-Date).AddSeconds(20)
                    $line = $null
                    while ((Get-Date) -lt $deadline) {
                        Start-Sleep -Milliseconds 150
                        $lines = @(Get-Content $VidyaClipsLog)
                        if ($lines.Count -gt $before) {
                            $line = $lines[$before..($lines.Count - 1)] | Where-Object { $_ -match '^saved ' } | Select-Object -Last 1
                            if ($line) { break }
                        }
                    }
                    if ($line -and $line -match '^saved (.+) \(([\d.]+) s video, ([\d.]+) MB, (\d+) AAC frames\) in (\d+) ms') {
                        $save = [pscustomobject]@{ ms = [int]$Matches[5]; path = $Matches[1]; seconds = [double]$Matches[2]; mb = [double]$Matches[3] }
                        Write-Host ("    save {0}: {1} ms -> {2}" -f $i, $save.ms, $save.path)
                        $stage.saves += $save
                    } else {
                        throw 'VidyaClips did not log a save within 20 s (is the hotkey registered?)'
                    }
                    if ($i -lt $SaveCount) { Start-Sleep -Seconds $SaveSpacingSeconds }
                }
            }

            foreach ($save in $stage.saves) {
                $info = Get-MediaInfo -Path $save.path
                if ($info) {
                    $video = $info.streams | Where-Object { $_.codec_type -eq 'video' -or $_.codec_name -in @('hevc', 'h264') } | Select-Object -First 1
                    $stage.clips += [pscustomobject]@{
                        path    = $save.path
                        save_ms = $save.ms
                        seconds = [math]::Round([double]$info.format.duration, 2)
                        mb      = [math]::Round([double]$info.format.size / 1MB, 1)
                        codec   = $video.codec_name
                        width   = $video.width
                        height  = $video.height
                        fps     = $video.avg_frame_rate
                        frames  = $video.nb_frames
                    }
                }
            }
        } catch {
            $stage.error = $_.Exception.Message
            $phaseErrors[$phase] = $stage.error
            Write-Warning "phase '$phase' failed: $($stage.error)"
        } finally {
            if ($obsWs) { try { $obsWs.Dispose() } catch {} }
            if ($obsProc -and -not $obsProc.HasExited) {
                Write-Host '  closing OBS...'
                try { $obsProc.CloseMainWindow() | Out-Null } catch {}
                if (-not $obsProc.WaitForExit(15000)) {
                    try { $obsProc.Kill() } catch {}
                    $obsProc.WaitForExit(5000) | Out-Null
                }
            }
            if ($appProc -and -not $appProc.HasExited) {
                try { $appProc.Kill() } catch {}
                $appProc.WaitForExit(5000) | Out-Null
            }
            $obsWs = $null
            $obsProc = $null
            $appProc = $null
            Start-Sleep -Seconds 3
        }
        $results[$phase] = $stage
    }
} finally {
    # Stop anything we started.
    foreach ($p in @($obsProc, $appProc)) {
        if ($p -and -not $p.HasExited) { try { $p.Kill() } catch {} }
    }
    # Restore configs exactly as they were.
    foreach ($name in @('global', 'websocket', 'vidyaclips')) {
        $b = $backup[$name]
        if ($b.existed -and $b.copy -and (Test-Path $b.copy)) {
            Copy-Item $b.copy $b.path -Force
        } elseif (-not $b.existed -and $b.path) {
            Remove-Item $b.path -Force -ErrorAction SilentlyContinue
        }
    }
    Write-Host ''
    Write-Host "Configs restored (backups in $BackupDir)" -ForegroundColor DarkGray
}

# ---------------------------------------------------------------------------
# report
# ---------------------------------------------------------------------------

function Format-Num($value, $digits = 1) {
    if ($null -eq $value) { return '-' }
    return ([double]$value).ToString("F$digits")
}

function Format-GpuList($process) {
    if (-not $process -or -not $process.gpu -or $process.gpu.Count -eq 0) { return '-' }
    ($process.gpu | ForEach-Object { "$($_.engine) $(Format-Num $_.avg)/$(Format-Num $_.peak)" }) -join '; '
}

$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$gpu = Get-CimInstance Win32_VideoController | Where-Object { $_.Name -match 'Radeon|AMD' } | Select-Object -First 1
$os = Get-CimInstance Win32_OperatingSystem | Select-Object -First 1
$obsVersion = (Get-Item $ObsExe).VersionInfo.ProductVersion
$ftVersion = (Get-Item (Join-Path (Split-Path $FortniteConfig -Parent) '..\..\..\..\..\..\..\Epic Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe') -ErrorAction SilentlyContinue)
$vidyaclipsTime = (Get-Item $VidyaClipsExe).LastWriteTime

$sb = New-Object System.Text.StringBuilder
function Add-Line([string]$text = '') { [void]$sb.AppendLine($text) }

Add-Line '# VidyaClips vs OBS Studio -- replay buffer benchmark'
Add-Line ''
Add-Line "Run: $(Get-Date -Format 'yyyy-MM-dd HH:mm')"
Add-Line ''
Add-Line '## Environment'
Add-Line ''
Add-Line "| Item | Value |"
Add-Line "| --- | --- |"
Add-Line "| CPU | $($cpu.Name.Trim()) ($($cpu.NumberOfCores)C/$($cpu.NumberOfLogicalProcessors)T) |"
Add-Line "| GPU | $($gpu.Name) |"
Add-Line "| Display | $($gpu.CurrentHorizontalResolution)x$($gpu.CurrentVerticalResolution) @ $($gpu.CurrentRefreshRate) Hz |"
Add-Line "| OS | $($os.Caption) $($os.Version) |"
Add-Line "| OBS | $obsVersion |"
Add-Line "| VidyaClips | $VidyaClipsExe (built $($vidyaclipsTime.ToString('yyyy-MM-dd HH:mm'))) |"
Add-Line "| Game | Fortnite windowed fullscreen, 1920x1080, 120 fps cap |"
Add-Line ''
Add-Line '## Method'
Add-Line ''
Add-Line "- One continuous Fortnite session; ${Seconds}s per phase, ${WarmupSeconds}s unrecorded warmup first."
Add-Line "- Phase order: $($Phases -join ' -> ')."
Add-Line '- Both recorders: HEVC, 1920x1080@120, CBR 30 Mbps, 1 s GOP, 30 s buffer, AAC 192 kbps 48 kHz stereo.'
Add-Line '- OBS: dedicated profile/scene (`vidyaclips_bench` / `VidyaClips Bench`), Display Capture, saved as `.mkv` via the built-in websocket.'
Add-Line '- VidyaClips: desktop duplication, `.mp4`, saved with the real hotkey path.'
Add-Line '- Frame pacing: PresentMon 2.6.1, frames not displayed to screen excluded, first 5 s of each phase trimmed.'
Add-Line '- Overhead: 1 Hz `\GPU Engine(*)\Utilization Percentage` per process plus `TotalProcessorTime` deltas. CPU is % of one core.'
Add-Line '- Saves: three consecutive 30 s saves per recorder while the buffer stayed full.'
Add-Line ''
Add-Line '## Game frame pacing'
Add-Line ''
Add-Line '| Phase | Frames | Avg FPS | 1% low | 0.1% low | p50 ms | p95 ms | p99 ms | Max ms |'
Add-Line '| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |'
foreach ($phase in $Phases) {
    $stage = $results[$phase]
    if (-not $stage) { continue }
    $pm = $stage.presentmon
    if (-not $pm) {
        Add-Line "| $phase | - | - | - | - | - | - | - | - |"
    } elseif ($pm.error) {
        Add-Line "| $phase | $($pm.error) | - | - | - | - | - | - | - |"
    } else {
        Add-Line ("| {0} | {1} | {2} | {3} | {4} | {5} | {6} | {7} | {8} |" -f `
            $phase, $pm.frames, (Format-Num $pm.avg_fps 2), (Format-Num $pm.low1_fps 2), (Format-Num $pm.low01_fps 2), `
            (Format-Num $pm.p50_ms 2), (Format-Num $pm.p95_ms 2), (Format-Num $pm.p99_ms 2), (Format-Num $pm.max_ms 2))
        if ($pm.avg_fps -lt 90) { Add-Line ''; Add-Line "> ! $phase averaged only $($pm.avg_fps) fps -- menus/loading screens cap at 60 fps; this phase is suspect."; Add-Line '' }
    }
}
if ($SkipPresentMon) { Add-Line ''; Add-Line '_PresentMon was skipped._'; Add-Line '' }

Add-Line ''
Add-Line '## Recorder overhead'
Add-Line ''
Add-Line '| Phase | Process | CPU % (1 core) | Peak RAM | GPU engines avg/peak % |'
Add-Line '| --- | --- | ---: | ---: | --- |'
foreach ($phase in $Phases) {
    $stage = $results[$phase]
    if (-not $stage -or -not $stage.sampling) { continue }
    foreach ($proc in $stage.sampling.processes) {
        Add-Line ("| {0} | {1} (pid {2}) | {3} | {4} MB | {5} |" -f `
            $phase, $proc.name, $proc.pid, (Format-Num $proc.cpu_pct_core 2), (Format-Num $proc.peak_ws_mb 0), (Format-GpuList $proc))
    }
}

Add-Line ''
Add-Line '## Replay save latency and output'
Add-Line ''
Add-Line '| Recorder | Trial | Save ms | Clip s | Size MB | Codec | Frames | Path |'
Add-Line '| --- | ---: | ---: | ---: | ---: | --- | ---: | --- |'
foreach ($phase in $Phases) {
    $stage = $results[$phase]
    if (-not $stage -or $stage.saves.Count -eq 0) { continue }
    $i = 0
    foreach ($clip in $stage.clips) {
        $i++
        Add-Line ("| {0} | {1} | {2} | {3} | {4} | {5} | {6} | `{7}` |" -f `
            $phase, $i, (Format-Num $clip.save_ms 1), (Format-Num $clip.seconds 2), (Format-Num $clip.mb 1), `
            $clip.codec, $clip.frames, $clip.path)
    }
}

Add-Line ''
Add-Line '## Verdict'
Add-Line ''
$base = $results['baseline']
$obsR = $results['obs']
$clipR = $results['vidyaclips']
if ($base -and $obsR -and $clipR -and $base.presentmon -and $obsR.presentmon -and $clipR.presentmon -and -not $base.presentmon.error -and -not $obsR.presentmon.error -and -not $clipR.presentmon.error) {
    $b = $base.presentmon
    $o = $obsR.presentmon
    $c = $clipR.presentmon
    Add-Line ('- Average FPS vs baseline: OBS {0:+0.0;-0.0}%, VidyaClips {1:+0.0;-0.0}%.' -f (($o.avg_fps / $b.avg_fps - 1) * 100), (($c.avg_fps / $b.avg_fps - 1) * 100))
    Add-Line ('- 1% low vs baseline: OBS {0:+0.0;-0.0}%, VidyaClips {1:+0.0;-0.0}%.' -f (($o.low1_fps / $b.low1_fps - 1) * 100), (($c.low1_fps / $b.low1_fps - 1) * 100))
    Add-Line ('- VidyaClips vs OBS: avg FPS {0:+0.0;-0.0}%, 1% low {1:+0.0;-0.0}%.' -f (($c.avg_fps / $o.avg_fps - 1) * 100), (($c.low1_fps / $o.low1_fps - 1) * 100))
}
$obsSaves = @($obsR.saves | Where-Object { $_ })
$clipSaves = @($clipR.saves | Where-Object { $_ })
if ($obsSaves.Count -and $clipSaves.Count) {
    $obsAvg = ($obsSaves | ForEach-Object { $_.ms } | Measure-Object -Average).Average
    $clipAvg = ($clipSaves | ForEach-Object { $_.ms } | Measure-Object -Average).Average
    Add-Line ('- Save latency: OBS {0:N0} ms vs VidyaClips {1:N0} ms ({2:N1}x).' -f $obsAvg, $clipAvg, ($obsAvg / $clipAvg))
}
foreach ($phase in $Phases) {
    $stage = $results[$phase]
    if ($stage -and $stage.error) { Add-Line "- **$phase failed:** $($stage.error)" }
}
$obsCpu = ($obsR.sampling.processes | Where-Object { $_.pid -eq $obsR.sampling.processes[-1].pid } | Select-Object -First 1)
$clipProc = $clipR.sampling.processes | Where-Object { $_.name -match 'vidyaclips' } | Select-Object -First 1
$obsProcStats = $obsR.sampling.processes | Where-Object { $_.name -match 'obs64' } | Select-Object -First 1
if ($obsProcStats -and $clipProc) {
    Add-Line ('- Recorder CPU: OBS {0:N2}% vs VidyaClips {1:N2}% of one core.' -f $obsProcStats.cpu_pct_core, $clipProc.cpu_pct_core)
}

Add-Line ''
Add-Line '## Notes'
Add-Line ''
Add-Line '- VidyaClips clips start at the keyframe at/before the cut, so their duration can overshoot the requested length by up to one GOP (1 s).'
Add-Line '- OBS was run with its preview window minimized to the tray, matching normal replay-buffer use.'
Add-Line '- PresentMon targets the game by PID; Xbox Game Bar / overlays can add noise. Menus run at 60 fps, so stay in gameplay.'
Add-Line '- Raw data: `presentmon\*.csv`, `sampling\*.csv`, `logs\`. Config backups: `backup\`.'
Add-Line ''
Add-Line '## Raw paths'
Add-Line ''
Add-Line "Data root: ``$Root``"

$reportPath = Join-Path $Root 'report.md'
Write-Utf8NoBom -Path $reportPath -Text $sb.ToString()

# Save machine-readable results too.
$jsonResult = [pscustomobject]@{
    date       = (Get-Date).ToString('o')
    seconds    = $Seconds
    phases     = $Phases
    results    = $results
    errors     = $phaseErrors
    report     = $reportPath
}
Write-Utf8NoBom -Path (Join-Path $Root 'results.json') -Text ($jsonResult | ConvertTo-Json -Depth 12)

Write-Host ''
Write-Host "Report: $reportPath" -ForegroundColor Green
if ($phaseErrors.Count) {
    Write-Host 'Some phases failed:' -ForegroundColor Yellow
    foreach ($k in $phaseErrors.Keys) { Write-Host "  $k : $($phaseErrors[$k])" -ForegroundColor Yellow }
}
Write-Host 'Done.'
