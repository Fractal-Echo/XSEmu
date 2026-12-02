# Testing the self-update end to end

The Windows launcher updates itself from the releases of this repository. `release.yml` publishes
`XSEmuLauncher-windows.zip` (the launcher and Qt) and `xsemu-manifest.json`, which names the
launcher's asset and its SHA-256. A release publishes no Core.

Proving that on a real Windows machine needs two releases: the launcher from release N replaces itself
with the launcher from release N+1.

## The test lever

Installing an update is a click in Settings → Updates, and the released launcher is built with
`XSEMU_DEV_TOOLS=OFF`, so it has no other way in. `XSEMU_UPDATE_TEST=install` adds one, for this test
only: the launcher takes the update a check finds, stages it, quits and lets its updater script
replace the files and restart it. A failed step ends the sequence. It also checks whether or not the
settings ask for checks.

Set it to anything else and the launcher records that it armed nothing. Unset — every normal run — the
variable does nothing at all. Everything it does goes into `update-test.log` beside the settings file
(`%LOCALAPPDATA%\XSEmu\XSEmuLauncher\`), one line per step with the versions, and to stderr.

## The test

Use a folder of your own, never an installed launcher, and give it a data folder of its own so the
test's settings and logs cannot touch yours:

```powershell
# The release that carries the lever, and a newer one for it to find.
$from = 'v0.1.1-pre.2'
$to   = 'v0.1.1-pre.3'

$root = "$env:TEMP\xsemu-selfupdate-test"
$app  = "$root\app"; $env:XSEMU_LAUNCHER_DATA = "$root\data"
Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $root | Out-Null

# 1. the from-release, unpacked into the scratch folder
$base = "https://github.com/zortos293/XSEmu/releases/download"
Invoke-WebRequest "$base/$from/xsemu-manifest.json" -OutFile "$root\from-manifest.json"
Invoke-WebRequest "$base/$from/XSEmuLauncher-windows.zip" -OutFile "$root\from.zip"
if ((Get-FileHash "$root\from.zip" -Algorithm SHA256).Hash -ne
    (Get-Content "$root\from-manifest.json" -Raw | ConvertFrom-Json).launcher.sha256) { throw 'the from-release archive is not its manifest hash' }
Expand-Archive "$root\from.zip" -DestinationPath "$root\from"
New-Item -ItemType Directory -Force $app | Out-Null
Copy-Item "$root\from\XSEmuLauncher\bin\*" $app -Recurse

# 2. arm the lever and let it run
$env:XSEMU_UPDATE_TEST = 'install'
Start-Process "$app\XSEmuLauncher.exe" -WorkingDirectory $app
```

The check compares versions, so `$to` only has to exist and be newer than `$from`; nothing points the
launcher at it.

The launcher checks six seconds in, installs the launcher, quits, and the updater script replaces its
files and starts it again. Watch it happen in `%TEMP%\xsemu-launcher-update.log` (the updater script's
own log) and in the data folder's `update-test.log`.

What has to be true afterwards:

- the launcher's files are the new release's, and Settings → Updates shows `$to`'s version;
- the data folder's `update-test.log` has `install: the launcher, <from> to <to>`;
- a `core\` folder an older release left in `$app` is untouched: the updater log says `keeping core\...`
  for anything staged under it, and a launcher update never replaces it.

Delete the scratch folder afterwards. Nothing in this test writes outside it and `%TEMP%`, and the
installed launcher, its settings and its saves are never opened.
