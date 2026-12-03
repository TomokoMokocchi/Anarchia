@echo off
rem Builds the macOS version (Anarchia.dmg) on GitHub's Macs, waits for it, and downloads it to
rem dist\mac\Anarchia.dmg. Needs the GitHub CLI (gh). GitHub builds what is PUSHED to the current
rem branch: commit and push first, local changes are not in the build.
setlocal EnableDelayedExpansion
cd /d "%~dp0..\.."

where gh >nul 2>nul || (echo The GitHub CLI ^(gh^) isn't installed: get it from https://cli.github.com & goto :fail)
gh auth status >nul 2>nul || (gh auth login || goto :fail)

for /f "delims=" %%b in ('git rev-parse --abbrev-ref HEAD') do set BRANCH=%%b
echo Branch: !BRANCH!
git fetch -q origin || (echo Couldn't reach GitHub. & goto :fail)

rem GitHub only offers "Run workflow" once the workflow file is on the default branch.
for /f "delims=" %%d in ('gh repo view --json defaultBranchRef --jq .defaultBranchRef.name') do set DEFAULT=%%d
git cat-file -e origin/!DEFAULT!:.github/workflows/mac.yml 2>nul || (
  echo The macOS workflow ^(.github\workflows\mac.yml^) isn't on GitHub's !DEFAULT! branch yet.
  echo Commit and push it first, then run this again.
  goto :fail
)
git cat-file -e origin/!BRANCH!:tools/mac/build-mac.sh 2>nul || (echo origin/!BRANCH! has no tools/mac/build-mac.sh: push this branch first. & goto :fail)

rem Warn about work that won't be in the build.
for /f %%n in ('git rev-list --count origin/!BRANCH!..HEAD') do if not "%%n"=="0" echo Note: %%n local commit^(s^) not pushed - they won't be in this build.
git status --porcelain | findstr . >nul && echo Note: uncommitted changes won't be in this build.

rem The newest run before we start one, to spot ours.
set OLD=none
for /f "delims=" %%i in ('gh run list --workflow mac.yml --limit 1 --json databaseId --jq ".[0].databaseId"') do set OLD=%%i

echo Starting the macOS build on GitHub...
gh workflow run mac.yml --ref !BRANCH! || goto :fail

set RUN=
for /l %%t in (1,1,30) do if not defined RUN (
  timeout /t 3 /nobreak >nul
  for /f "delims=" %%i in ('gh run list --workflow mac.yml --branch !BRANCH! --limit 1 --json databaseId --jq ".[0].databaseId"') do if not "%%i"=="!OLD!" set RUN=%%i
)
if not defined RUN (echo The run didn't show up: check the repo's Actions tab. & goto :fail)

echo Run !RUN! - waiting for it to finish ^(usually 10-20 minutes^)...
gh run watch !RUN! --exit-status || (
  echo The build failed.
  rem GitHub's own reason first, such as a runner that no longer exists, then the failed steps' log.
  for /f "delims=" %%j in ('gh api repos/{owner}/{repo}/actions/runs/!RUN!/jobs --jq ".jobs[0].id"') do gh api repos/{owner}/{repo}/check-runs/%%j/annotations --jq ".[].message"
  gh run view !RUN! --log-failed
  goto :fail
)

if exist dist\mac rmdir /s /q dist\mac
gh run download !RUN! -n Anarchia-macOS -D dist\mac || goto :fail
echo.
echo Done: dist\mac\Anarchia.dmg
explorer dist\mac
pause
exit /b 0

:fail
pause
exit /b 1
