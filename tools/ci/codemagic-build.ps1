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
  [switch]$Watch
)
$ErrorActionPreference = "Stop"

# App id = the segment of the webhook URL (Codemagic -> app -> Webhooks). Override via env if needed.
$appId = if ($env:CODEMAGIC_APP_ID) { $env:CODEMAGIC_APP_ID } else { "6b10e5ec99e643e8212b8dd6" }

# Token: env var wins, else the Secrets file.
$tokenFile = if ($env:CODEMAGIC_TOKEN_FILE) { $env:CODEMAGIC_TOKEN_FILE } else { Join-Path $HOME "Documents\Secrets\codemagic_token.txt" }
$token = $env:CODEMAGIC_API_TOKEN
if (-not $token -and (Test-Path $tokenFile)) { $token = (Get-Content -Raw $tokenFile).Trim() }
if (-not $token) { Write-Error "No Codemagic API token. Set `$env:CODEMAGIC_API_TOKEN or put it in $tokenFile"; exit 1 }

$headers = @{ "x-auth-token" = $token; "Content-Type" = "application/json" }
$body = @{ appId = $appId; workflowId = $Workflow; branch = $Branch } | ConvertTo-Json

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
