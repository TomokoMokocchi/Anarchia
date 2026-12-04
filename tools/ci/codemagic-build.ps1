<#
Trigger a Codemagic build from the terminal (no dashboard click-through) and optionally watch it.

    pwsh tools/ci/codemagic-build.ps1                 # ios-app on main
    pwsh tools/ci/codemagic-build.ps1 -Watch          # + poll status until it finishes
    pwsh tools/ci/codemagic-build.ps1 mac-app -Watch  # a different workflow
    pwsh tools/ci/codemagic-build.ps1 ios-app dev      # a different branch

Codemagic builds the branch's LATEST PUSHED commit on GitHub, so push first (you do all git).

Token: read from $env:CODEMAGIC_API_TOKEN, else from the file below. Generate one in Codemagic ->
your avatar -> Personal account / Team -> Integrations -> Codemagic API -> "Show"/"Generate". Never
commit it; the default file lives outside the repo.
#>
[CmdletBinding()]
param(
  [string]$Workflow = "ios-app",
  [string]$Branch = "main",
  [switch]$Watch,
  # Download the finished build's artifacts into this folder (implies -Watch). Pulls .dmg/.ipa/.app.zip
  # straight into our dist/ so a release has every platform's file. Empty = don't download.
  [string]$Download = "",
  # By default we cancel this app's queued/running builds before starting a new one (so they don't pile
  # up). Pass this to keep them and build concurrently.
  [switch]$NoCancelPrevious,
  # Just cancel this app's queued/running builds and exit (don't trigger anything). Use this ONCE before
  # launching several workflows in parallel, then pass -NoCancelPrevious to each so they don't cancel
  # each other (the list API doesn't expose the workflow, so a cancel can't be scoped per-workflow).
  [switch]$CancelOnly
)
$ErrorActionPreference = "Stop"
if ($Download) { $Watch = $true }

# App id = the segment of the webhook URL (Codemagic -> app -> Webhooks). Override via env if needed.
$appId = if ($env:CODEMAGIC_APP_ID) { $env:CODEMAGIC_APP_ID } else { "6b10e5ec99e643e8212b8dd6" }

# Token: env var wins, else the Secrets file.
$tokenFile = if ($env:CODEMAGIC_TOKEN_FILE) { $env:CODEMAGIC_TOKEN_FILE } else { Join-Path $HOME "Documents\Secrets\codemagic_token.txt" }
$token = $env:CODEMAGIC_API_TOKEN
if (-not $token -and (Test-Path $tokenFile)) { $token = (Get-Content -Raw $tokenFile).Trim() }
if (-not $token) { Write-Error "No Codemagic API token. Set `$env:CODEMAGIC_API_TOKEN or put it in $tokenFile"; exit 1 }

$headers = @{ "x-auth-token" = $token; "Content-Type" = "application/json" }
$body = @{ appId = $appId; workflowId = $Workflow; branch = $Branch } | ConvertTo-Json

# Cancel any builds for THIS app that are still queued or running before starting a new one. Stopping
# the local watcher never stops the remote build, so without this, repeated runs pile up on Codemagic
# (and outdated queued builds get auto-cancelled, sometimes taking the new one with them). Opt out with
# -NoCancelPrevious / $env:CODEMAGIC_NO_CANCEL=1 if you ever want concurrent builds.
$noCancel = ($NoCancelPrevious -or ($env:CODEMAGIC_NO_CANCEL -eq "1")) -and -not $CancelOnly
if (-not $noCancel) {
  Write-Host "Cancelling any queued/running builds for this app first..."
  try {
    $list = Invoke-RestMethod -Method Get -Uri "https://api.codemagic.io/builds?appId=$appId" -Headers $headers
    $active = @("queued", "preparing", "fetching", "building", "testing", "publishing", "running")
    $cancelled = 0
    foreach ($prev in $list.builds) {
      if ($prev.appId -and $prev.appId -ne $appId) { continue }
      # Only cancel the SAME workflow's builds, so a parallel mac + ios run doesn't cancel each other.
      if ($prev.workflowId -and $prev.workflowId -ne $Workflow) { continue }
      if (-not ($active -contains $prev.status)) { continue }
      $bid = if ($prev._id) { $prev._id } elseif ($prev.buildId) { $prev.buildId } else { $null }
      if (-not $bid) { continue }
      try {
        Invoke-RestMethod -Method Post -Uri "https://api.codemagic.io/builds/$bid/cancel" -Headers $headers | Out-Null
        Write-Host "  cancelled $bid ($($prev.status))"
        $cancelled++
      } catch { Write-Host "  (couldn't cancel $bid): $($_.Exception.Message)" }
    }
    if ($cancelled -gt 0) { Start-Sleep -Seconds 5 } # let Codemagic settle so the new build isn't swept up as 'outdated'
    else { Write-Host "  none were active." }
  } catch { Write-Host "  (couldn't list builds to cancel, continuing): $($_.Exception.Message)" }
}

if ($CancelOnly) { Write-Host "Cancel-only: done."; exit 0 }

Write-Host "Starting Codemagic build: workflow=$Workflow branch=$Branch"
try {
  $resp = Invoke-RestMethod -Method Post -Uri "https://api.codemagic.io/builds" -Headers $headers -Body $body
} catch {
  Write-Error "Trigger failed: $($_.Exception.Message). Check the token, that workflow '$Workflow' exists in codemagic.yaml, and that the branch is pushed."
  exit 1
}
$buildId = $resp.buildId
$url = "https://codemagic.io/app/$appId/build/$buildId"
Write-Host "Build started: $buildId"
Write-Host "Logs / artifacts: $url"

if (-not $Watch) { exit 0 }

Write-Host "Watching (Ctrl+C to stop watching; the build keeps running)..."
$done = @("finished", "failed", "canceled", "timeout", "skipped")
while ($true) {
  Start-Sleep -Seconds 20
  try {
    $b = Invoke-RestMethod -Method Get -Uri "https://api.codemagic.io/builds/$buildId" -Headers $headers
  } catch { Write-Host "  (status check failed, retrying) $($_.Exception.Message)"; continue }
  $status = $b.build.status
  Write-Host ("  {0}  {1}" -f (Get-Date -Format "HH:mm:ss"), $status)
  if ($done -contains $status) {
    Write-Host ""
    if ($status -eq "finished") { Write-Host "BUILD PASSED. Artifacts: $url" }
    else { Write-Host "BUILD $($status.ToUpper()). Open the log to see what broke: $url" }
    break
  }
}

if ($status -ne "finished") { exit 1 }
if (-not $Download) { exit 0 }

# Pull the build's artifacts into $Download. Codemagic sometimes wraps an artifact in an extra .zip;
# un-wrap those so the release gets the real Anarchia.dmg / Anarchia.ipa (and the simulator .app.zip).
New-Item -ItemType Directory -Force -Path $Download | Out-Null
# The Codemagic API spells the field "artefacts" (British); keep "artifacts" as a fallback in case
# that ever changes. (Reading the wrong name is what used to make a passing build look artifact-less.)
$arts = $b.build.artefacts
if (-not $arts -or $arts.Count -eq 0) { $arts = $b.build.artifacts }
if (-not $arts -or $arts.Count -eq 0) { Write-Error "Build finished but reported no artifacts."; exit 1 }
foreach ($a in $arts) {
  $name = $a.name
  $dest = Join-Path $Download $name
  Write-Host "Downloading $name ..."
  Invoke-WebRequest -Uri $a.url -Headers @{ "x-auth-token" = $token } -OutFile $dest
  # If this download is a wrapper zip around a single real artifact (.dmg/.ipa/.app.zip), extract it.
  if ($name -match '\.zip$' -and $name -notmatch '\.app\.zip$') {
    $tmp = Join-Path $Download ("_unzip_" + [IO.Path]::GetFileNameWithoutExtension($name))
    if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
    try {
      Expand-Archive -Path $dest -DestinationPath $tmp -Force
      Get-ChildItem -Recurse -File $tmp | Where-Object { $_.Name -match '\.(dmg|ipa)$' -or $_.Name -match '\.app\.zip$' } | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $Download $_.Name) -Force
        Write-Host "  extracted $($_.Name)"
      }
      Remove-Item -Recurse -Force $tmp
      Remove-Item -Force $dest   # drop the wrapper zip
    } catch { Write-Host "  (couldn't unzip $name, keeping it as-is): $($_.Exception.Message)" }
  }
}
Write-Host "Artifacts in $Download :"
Get-ChildItem $Download | Where-Object { $_.Name -match '\.(dmg|ipa)$' -or $_.Name -match '\.app\.zip$' } | ForEach-Object { Write-Host ("  {0}  {1:N0} bytes" -f $_.Name, $_.Length) }
