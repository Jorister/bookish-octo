# Prepare-Obs.ps1
#
# Creates (or refreshes) a dedicated OBS profile and scene collection that
# match VidyaClips's benchmark settings, without touching the user's existing
# profiles or collections.
#
#   profile      vidyaclips_bench   HEVC / CBR 30 Mbps / 1 s GOP / 1080p120
#   collection   VidyaClips Bench   one display capture + desktop audio
#
# The collection is cloned from the user's current scene collection so the
# on-disk schema always matches the installed OBS version. Only a Display
# Capture source and a Desktop Audio source are kept.

[CmdletBinding()]
param(
    [string]$ObsRoot = (Join-Path $env:APPDATA 'obs-studio'),
    [string]$ProfileName = 'vidyaclips_bench',
    [string]$CollectionName = 'VidyaClips Bench',
    [string]$ObsOutDir = 'F:\temp\opencode\vidyaclips-bench\obs',
    [int]$BitrateKbps = 30000,
    [int]$KeyintSec = 1,
    [int]$BufferSeconds = 30
)

$ErrorActionPreference = 'Stop'

function Write-Utf8NoBom {
    param([string]$Path, [string]$Text)
    $dir = Split-Path -Parent $Path
    if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [System.IO.File]::WriteAllText($Path, $Text + "`r`n", [System.Text.UTF8Encoding]::new($false))
}

function Write-JsonNoBom {
    param([string]$Path, $Object, [int]$Depth = 40)
    Write-Utf8NoBom -Path $Path -Text ($Object | ConvertTo-Json -Depth $Depth)
}

$profilesDir = Join-Path $ObsRoot 'basic\profiles'
$scenesDir = Join-Path $ObsRoot 'basic\scenes'
$profileDir = Join-Path $profilesDir $ProfileName
$collectionPath = Join-Path $scenesDir "$CollectionName.json"

New-Item -ItemType Directory -Force -Path $profileDir, $scenesDir, $ObsOutDir | Out-Null

# ---------------------------------------------------------------------------
# Scene collection: clone the user's collection and keep only what we need.
# ---------------------------------------------------------------------------

$templatePath = Join-Path $scenesDir 'Untitled.json'
if (-not (Test-Path $templatePath)) {
    $templatePath = Get-ChildItem $scenesDir -Filter *.json |
        Where-Object { (Get-Content $_.FullName -Raw) -match 'monitor_capture' } |
        Sort-Object Length | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $templatePath -or -not (Test-Path $templatePath)) {
    throw "No OBS scene collection to clone from in $scenesDir"
}

$src = Get-Content $templatePath -Raw | ConvertFrom-Json
$displayTpl = $src.sources | Where-Object { $_.id -eq 'monitor_capture' -and $_.settings.monitor_id } | Select-Object -First 1
if (-not $displayTpl) {
    $displayTpl = $src.sources | Where-Object { $_.id -eq 'monitor_capture' } | Select-Object -First 1
}
if (-not $displayTpl) { throw "Template collection has no monitor_capture source" }

$sceneTpl = $src.sources | Where-Object { $_.id -eq 'scene' -and $_.settings.items.Count -ge 1 } | Select-Object -First 1
if (-not $sceneTpl) { throw "Template collection has no scene with items" }

# Any audio source works as a structural template; we only need its fields.
$audioTpl = $src.sources | Where-Object { $_.id -like 'wasapi_*' } | Select-Object -First 1
if (-not $audioTpl) { throw "Template collection has no WASAPI source to clone" }

$display = $displayTpl | ConvertTo-Json -Depth 20 | ConvertFrom-Json
$display.name = 'Display'
$display.uuid = [guid]::NewGuid().ToString()
$display.settings.capture_cursor = $false

$audio = $audioTpl | ConvertTo-Json -Depth 20 | ConvertFrom-Json
$audio.name = 'Desktop Audio'
$audio.uuid = [guid]::NewGuid().ToString()
$audio.id = 'wasapi_output_capture'
$audio.versioned_id = 'wasapi_output_capture'
$audio.settings = [pscustomobject]@{ device_id = 'default' }

$scene = $sceneTpl | ConvertTo-Json -Depth 30 | ConvertFrom-Json
$scene.name = 'Game'
$scene.uuid = [guid]::NewGuid().ToString()
$item = $scene.settings.items[0]
$item.name = 'Display'
$item.source_uuid = $display.uuid
$scene.settings.id_counter = 1
$scene.settings.items = @($item)

$col = $src | ConvertTo-Json -Depth 40 | ConvertFrom-Json
$col.name = $CollectionName
$col.sources = @($scene, $display, $audio)
$col.groups = @()
$col.scene_order = @([pscustomobject]@{ name = 'Game' })
$col.current_scene = 'Game'
$col.current_program_scene = 'Game'
$col.saved_projectors = @()
foreach ($legacy in @('DesktopAudioDevice1', 'AuxAudioDevice1')) {
    if ($col.PSObject.Properties[$legacy]) { $col.PSObject.Properties.Remove($legacy) }
}
Write-JsonNoBom -Path $collectionPath -Object $col

# ---------------------------------------------------------------------------
# Profile: advanced output, replay buffer on, HEVC CBR, 1080p120.
# ---------------------------------------------------------------------------

$bitrateText = [string]$BitrateKbps
$ini = @"
[General]
Name=$ProfileName

[Output]
Mode=Advanced
FilenameFormatting=%CCYY-%MM-%DD %hh-%mm-%ss

[SimpleOutput]
RecRBPrefix=Replay
RecRBSuffix=

[AdvOut]
RecType=Standard
RecFilePath=$($ObsOutDir -replace '\\','\\')
RecFormat2=mkv
RecEncoder=h265_texture_amf
RecUseRescale=false
RecRescaleRes=1920x1080
RecTracks=1
RecRB=true
RecRBTime=$BufferSeconds
RecRBSize=512
RecAudioEncoder=ffmpeg_aac
AudioEncoder=ffmpeg_aac
Track1Bitrate=192
Encoder=h265_texture_amf

[Video]
BaseCX=1920
BaseCY=1080
OutputCX=1920
OutputCY=1080
FPSType=1
FPSInt=120
ScaleType=bicubic
ColorFormat=NV12
ColorSpace=709
ColorRange=Partial
SdrWhiteLevel=300
HdrNominalPeakLevel=1000

[Audio]
SampleRate=48000
ChannelSetup=Stereo
MonitoringDeviceId=default
MonitoringDeviceName=Default
"@
Write-Utf8NoBom -Path (Join-Path $profileDir 'basic.ini') -Text $ini

$encoder = [ordered]@{
    rate_control = 'CBR'
    bitrate      = $BitrateKbps
    keyint_sec   = $KeyintSec
    preset       = 'quality'
    bf           = 2
}
Write-JsonNoBom -Path (Join-Path $profileDir 'recordEncoder.json') -Object $encoder -Depth 5

Write-Host "OBS profile   : $profileDir"
Write-Host "OBS collection: $collectionPath"
Write-Host "OBS output    : $ObsOutDir"
Write-Host "Encoder       : HEVC CBR $BitrateKbps kbps, GOP $KeyintSec s, 1920x1080@120, buffer $BufferSeconds s"
