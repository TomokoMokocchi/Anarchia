tools\linux: Linux .deb build (cargo xtask deb, also part of cargo xtask dist when WSL is installed).
tools\vm:    VirtualBox image build (cargo xtask vm).
ffmpeg / yt-dlp are no longer bundled.
tools\mac:   macOS .app + .dmg (run tools/mac/build-mac.sh on a Mac, or the "macOS build" GitHub Action;
             tools\mac\build-mac-github.bat starts that Action, waits, and downloads dist\mac\Anarchia.dmg).
