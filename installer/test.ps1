# Installs NearDisk, checks the drive against a real network share, and uninstalls it.
# This changes the computer it runs on, so it is meant for CI.
$ErrorActionPreference = 'Stop'
if (-not $env:CI) { throw 'Only run this in CI.' }
function Check([string]$what, [scriptblock]$test, [int]$seconds = 30) {
    $end = (Get-Date).AddSeconds($seconds)
    do {
        try { if (& $test) { return "ok: $what" } } catch { }
        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $end)
    Get-Content "$data\neardisk.log", "$data\status.json" -ErrorAction SilentlyContinue
    Get-ScheduledTask NearDisk -ErrorAction SilentlyContinue | Get-ScheduledTaskInfo | Out-Host
    Get-ChildItem "$env:ProgramFiles\NearDisk" -ErrorAction SilentlyContinue | Out-Host
    throw "failed: $what"
}
function Tree([string]$root) {
    (Get-ChildItem $root -Recurse -File | ForEach-Object {
        $_.FullName.Substring($root.Length).TrimStart('\') + ' ' + (Get-FileHash $_.FullName).Hash
    } | Sort-Object) -join "`n"
}

$data = "$env:LOCALAPPDATA\NearDisk"
$source = New-Item -ItemType Directory "$env:RUNNER_TEMP\share"
foreach ($i in 1..40) {
    $folder = New-Item -ItemType Directory "$source\Folder $($i % 7)\Sub $i"
    $bytes = New-Object byte[] ($i * 30011)
    (New-Object Random $i).NextBytes($bytes)
    [IO.File]::WriteAllBytes("$folder\file $i.bin", $bytes)
}
Add-Type -AssemblyName System.Drawing
$picture = New-Object Drawing.Bitmap 640, 400
$picture.Save("$source\picture.png", [Drawing.Imaging.ImageFormat]::Png)
$picture.Dispose()
New-SmbShare -Name neardisk-test -Path $source -FullAccess ([Security.Principal.WindowsIdentity]::GetCurrent().Name) | Out-Null
New-Item -ItemType Directory -Force $data | Out-Null
"share = '\\localhost\neardisk-test'`nletter = 'N'`nlabel = 'Test'`nthumbnails = true" | Set-Content "$data\config.toml" -Encoding ascii

$setup = Start-Process dist\NearDisk-Setup.exe '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -Wait -PassThru
if ($setup.ExitCode) { throw "Setup failed with code $($setup.ExitCode)" }
Check 'the scheduled task exists' { Get-ScheduledTask NearDisk }
Check 'the drive appears' { Test-Path N:\ }
Check 'it is visible to every program' { -not (Select-String 'without administrator rights' "$data\neardisk.log") }
Check 'it looks like a local NTFS drive' {
    $drive = [IO.DriveInfo]'N'
    $drive.DriveType -eq 'Fixed' -and $drive.DriveFormat -eq 'NTFS' -and $drive.VolumeLabel -eq 'Test'
}
Check 'Windows Search can identify it' { (Get-CimInstance Win32_Volume -Filter "DriveLetter='N:'").DeviceID -like '\\?\Volume{*' }
Check 'the contents are identical' { (Tree N:\) -eq (Tree "$source") }
Check 'files are kept on this PC' { (Get-Content "$data\status.json" | ConvertFrom-Json).cached -gt 20MB }
Check 'thumbnails are prepared by a helper' { (Get-Process neardisk).Count -gt 1 } 60
Check 'and none are left to do' { (Get-Content "$data\status.json" | ConvertFrom-Json).thumbnails -eq 0 -and (Get-Process neardisk).Count -eq 1 } 60
$file = Get-ChildItem $source -Recurse -File -Filter *.bin | Select-Object -Last 1
$copy = 'N:' + $file.FullName.Substring("$source".Length)
$date = $file.LastWriteTimeUtc
$bytes = [IO.File]::ReadAllBytes($file.FullName)
$bytes[5000] = $bytes[5000] -bxor 255
[IO.File]::WriteAllBytes($file.FullName, $bytes)
[IO.File]::SetLastWriteTimeUtc($file.FullName, $date)
Check 'an edit that keeps size and date is noticed' { (Get-FileHash $copy).Hash -eq (Get-FileHash $file.FullName).Hash }
Set-Content "$source\newer.bin" 'replaced'
Get-FileHash $copy | Out-Null
Check 'a file can be replaced right after reading it' { Move-Item "$source\newer.bin" $file.FullName -Force; $true } 3
Check 'the replacement shows up' { (Get-Content $copy) -eq 'replaced' }
Set-Content "$source\Folder 1\added.txt" 'new'
Check 'a new file shows up' { (Get-Content 'N:\Folder 1\added.txt') -eq 'new' }
Remove-Item "$source\Folder 2" -Recurse
Check 'a removed folder disappears' { -not (Test-Path 'N:\Folder 2') }
$tree = Tree N:\
Check 'everything was read' { $tree -eq (Tree "$source") }
Stop-Service LanmanServer -Force
Check 'kept files open without the server' { (Tree N:\) -eq $tree }
Start-Service LanmanServer
Set-Content "$source\back.txt" 'back'
Check 'it goes on when the server is back' { (Get-Content N:\back.txt) -eq 'back' } 90
Check 'writing is refused' { try { [IO.File]::WriteAllText('N:\x.txt', 'x'); $false } catch { $true } }

Get-Content "$data\neardisk.log"
$uninstall = Start-Process "$env:ProgramFiles\NearDisk\unins000.exe" '/VERYSILENT /SUPPRESSMSGBOXES' -Wait -PassThru
if ($uninstall.ExitCode) { throw "Uninstall failed with code $($uninstall.ExitCode)" }
Check 'the drive is gone' { -not (Test-Path N:\) }
Check 'the scheduled task is gone' { -not (Get-ScheduledTask NearDisk -ErrorAction SilentlyContinue) }
Check 'the programs are gone' { -not (Test-Path "$env:ProgramFiles\NearDisk") }
Check 'the settings and index are gone' { -not (Test-Path $data) }
Check 'the files on the share are still there' { (Get-ChildItem $source -Recurse -File).Count -gt 30 }
exit 0
