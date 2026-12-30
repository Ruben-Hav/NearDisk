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
    Get-Content "$data\neardisk.log", "$data\NearDiskCache\status.json" -ErrorAction SilentlyContinue
    Get-ScheduledTask NearDisk -ErrorAction SilentlyContinue | Get-ScheduledTaskInfo | Out-Host
    Get-ChildItem "$env:ProgramFiles\NearDisk" -ErrorAction SilentlyContinue | Out-Host
    throw "failed: $what"
}
function Tree([string]$root) {
    (Get-ChildItem $root -Recurse -File | ForEach-Object {
        $_.FullName.Substring($root.Length).TrimStart('\') + ' ' + (Get-FileHash $_.FullName).Hash
    } | Sort-Object) -join "`n"
}

# Asks Windows for a thumbnail, but only if it already made one.
$thumbnails = @'
using System; using System.Runtime.InteropServices;
[ComImport, Guid("F676C15D-596A-4CE2-8234-33996F445DB1"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IThumbnailCache {
    [PreserveSig] int GetThumbnail(IntPtr item, uint size, uint flags, out IntPtr bitmap, IntPtr outFlags, IntPtr id);
}
public static class Thumbnails {
    [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = false)]
    static extern void SHCreateItemFromParsingName(string path, IntPtr context, ref Guid id, out IntPtr item);
    public static bool Kept(string path) {
        var id = new Guid("43826D1E-E718-42EE-BC55-A1E261C37BFE");
        var cache = Type.GetTypeFromCLSID(new Guid("50EF4544-AC9F-4A8E-B21B-8A26180DB13F"));
        IntPtr item, bitmap;
        SHCreateItemFromParsingName(path, IntPtr.Zero, ref id, out item);
        int result = ((IThumbnailCache)Activator.CreateInstance(cache)).GetThumbnail(item, 256, 1, out bitmap, IntPtr.Zero, IntPtr.Zero);
        if (bitmap != IntPtr.Zero) Marshal.Release(bitmap);
        Marshal.Release(item);
        return result >= 0;
    }
}
'@

# The icon next to the clock, and the panel that a click opens.
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Tray {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowW(string type, string name);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint message, IntPtr a, IntPtr b);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("advapi32.dll")] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll")] static extern bool GetTokenInformation(IntPtr token, int kind, byte[] info, int size, out int needed);
    static IntPtr Window { get { return FindWindowW("NearDiskTray", null); } }
    public static bool Exists { get { return Window != IntPtr.Zero; } }
    public static bool Open { get { return IsWindowVisible(Window); } }
    public static void Click() { PostMessageW(Window, 0x8001, IntPtr.Zero, (IntPtr)0x400); }
    public static void ClickGear() {
        long dpi = GetDpiForWindow(Window);
        PostMessageW(Window, 0x202, IntPtr.Zero, (IntPtr)(414 * dpi / 96 | (22 * dpi / 96) << 16));
    }
    [StructLayout(LayoutKind.Sequential)] struct Data { public IntPtr Kind; public int Size; public IntPtr Text; }
    [DllImport("user32.dll")] static extern IntPtr SendMessageW(IntPtr window, uint message, IntPtr sender, ref Data data);
    // What a program does that shares the icon.
    public static int SendCard(string card) {
        var text = System.Text.Encoding.UTF8.GetBytes(card);
        var data = new Data { Kind = (IntPtr)0x4e440001, Size = text.Length, Text = Marshal.AllocHGlobal(text.Length) };
        Marshal.Copy(text, 0, data.Text, text.Length);
        return (int)SendMessageW(Window, 0x4a, IntPtr.Zero, ref data);
    }
    // 0x2000 is a normal program, 0x3000 one with administrator rights.
    public static int Level(IntPtr process) {
        IntPtr token; int needed; var info = new byte[64];
        if (!OpenProcessToken(process, 8, out token) || !GetTokenInformation(token, 25, info, 64, out needed)) return 0;
        return BitConverter.ToInt32(info, needed - 4);
    }
}
'@

$data = "$env:LOCALAPPDATA\NearDisk"
function Incomplete { @((Get-Content "$data\NearDiskCache\status.json" | ConvertFrom-Json).incomplete) }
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

foreach ($name in 'neardisk', 'neardisk-settings') {
    if ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes("$PWD\target\release\$name.exe")) -match '(?i)vcruntime\d+\.dll') {
        throw "failed: $name needs a library that not every PC has"
    }
}
'ok: the programs need no other files'
$setup = Start-Process dist\NearDisk-Setup.exe '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -Wait -PassThru
if ($setup.ExitCode) { throw "Setup failed with code $($setup.ExitCode)" }
Check 'the scheduled task exists' { Get-ScheduledTask NearDisk }
Check 'the drive appears' { Test-Path N:\ }
Check 'it is visible to every program' { -not (Select-String 'without administrator rights' "$data\neardisk.log") }
Check 'it looks like a local NTFS drive' {
    $drive = [IO.DriveInfo]'N'
    $drive.DriveType -eq 'Fixed' -and $drive.DriveFormat -eq 'NTFS' -and $drive.VolumeLabel -eq 'Test'
}
Check 'there is an icon for it' { [Tray]::Exists }
Check 'a click shows the panel' { if (-not [Tray]::Open) { [Tray]::Click(); Start-Sleep 1 }; [Tray]::Open }
[Tray]::ClickGear()
Check 'and the gear the settings, without administrator rights' { [Tray]::Level((Get-Process neardisk-settings).Handle) -eq 0x2000 }
Stop-Process -Name neardisk-settings
Check 'another program can share the icon' { [Tray]::SendCard('{"title":"Backup","state":"Fine"}') -eq 1 -and [Tray]::SendCard('?') -eq 0 }
Check 'Windows Search can identify it' { (Get-CimInstance Win32_Volume -Filter "DriveLetter='N:'").DeviceID -like '\\?\Volume{*' }
Check 'the contents are identical' { (Tree N:\) -eq (Tree "$source") }
Check 'files are kept on this PC' { (Get-Content "$data\NearDiskCache\status.json" | ConvertFrom-Json).cached -gt 20MB }
# Some versions of Windows look for thumbnails of this drive under another name, unless the program
# looked at a normal drive first. Explorer always did, so this does the same in a new process.
Check 'Windows has a thumbnail that nobody asked for' {
    Start-Job -ArgumentList $thumbnails {
        Add-Type $args[0]
        [Thumbnails]::Kept("$env:windir\explorer.exe") | Out-Null
        [Thumbnails]::Kept('N:\picture.png')
    } | Receive-Job -Wait -AutoRemoveJob
} 60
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
$broken = [IO.FileStream]::new('N:\broken.bin', 'Create', 'Write', 'ReadWrite', 1)
$broken.Write($bytes, 0, 10)
$lock = [IO.File]::Open("$source\broken.bin", 'Open', 'ReadWrite', 'ReadWrite')
$lock.Lock(10, 1MB)
$broken.Write($bytes, 0, 1000)
$broken.Close()
$lock.Close()
Check 'a file that was not saved completely is reported' {
    (Incomplete) -contains 'broken.bin' -and (Select-String 'get everything of broken.bin' "$data\neardisk.log")
}
Remove-Item N:\broken.bin
Check 'and not any more after deleting it' { (Incomplete).Count -eq 0 }
Stop-Service LanmanServer -Force
Check 'a kept file gives an error without the server' {
    try { [IO.File]::ReadAllBytes($copy) | Out-Null; $false } catch [IO.IOException] { $true }
}
Check 'folders still show without the server' { (Get-ChildItem N:\).Count -eq (Get-ChildItem "$source").Count }
Start-Service LanmanServer
Check 'kept files open again with the server' { (Tree N:\) -eq $tree } 90
Set-Content "$source\back.txt" 'back'
Check 'it goes on when the server is back' { (Get-Content N:\back.txt) -eq 'back' } 90

Check 'a file can be saved' { [IO.File]::WriteAllText('N:\note.txt', 'saved'); (Get-Content "$source\note.txt") -eq 'saved' } 1
Check 'a file can be renamed' { Rename-Item N:\note.txt renamed.txt; (Test-Path "$source\renamed.txt") -and -not (Test-Path "$source\note.txt") } 1
$folder = Get-Item "$source\Folder 3"
Check 'a folder can be copied' { Copy-Item "$env:RUNNER_TEMP\share\Folder 3" N:\Copy -Recurse; (Tree "$source\Copy") -eq (Tree $folder.FullName) } 1
Check 'a folder can be moved' { Move-Item N:\Copy 'N:\Folder 4\Moved'; (Tree "$source\Folder 4\Moved") -eq (Tree $folder.FullName) } 1
Check 'a folder can be deleted' { Remove-Item 'N:\Folder 4\Moved' -Recurse; -not (Test-Path "$source\Folder 4\Moved") } 1
$open = [IO.File]::Open('N:\renamed.txt', 'Open', 'ReadWrite', 'Read')
Check 'a file that is being edited is locked on the server' { try { [IO.File]::OpenWrite('\\localhost\neardisk-test\renamed.txt').Close(); $false } catch { $true } } 1
$open.Close()
Check 'and not any more after closing' { [IO.File]::OpenWrite('\\localhost\neardisk-test\renamed.txt').Close(); $true } 3
$open = [IO.File]::Open('N:\open.txt', 'Create', 'ReadWrite', 'ReadWrite, Delete')
Remove-Item N:\open.txt
$open.Write([byte[]](1..100), 0, 100)
$open.Flush($true)
Start-Sleep 3
Check 'a deleted file can be used until it is closed' { $open.Length -eq 100 } 1
$open.Close()
Check 'and is gone after that' { -not (Test-Path N:\open.txt) -and -not (Test-Path "$source\open.txt") } 3
Check 'administrators and the server see the same' { (Tree N:\) -eq (Tree "$source") }

Add-Type -AssemblyName Microsoft.VisualBasic
[Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile('N:\renamed.txt', 'OnlyErrorDialogs', 'SendToRecycleBin')
Get-ChildItem N:\ -Force | Out-Host
Get-ChildItem "$source\`$RECYCLE.BIN" -Recurse -Force -ErrorAction SilentlyContinue | Out-Host
$bin = (New-Object -ComObject Shell.Application).NameSpace(10)
$deleted = { $bin.Items() | Where-Object { $_.ExtendedProperty('System.Recycle.DeletedFrom') -like 'N:\*' } }
Check 'a deleted file goes to the Recycle Bin' { -not (Test-Path N:\renamed.txt) -and @(& $deleted).Count -eq 1 } 5
@(& $deleted)[0].InvokeVerb('undelete')
Check 'and can be put back' { (Get-Content "$source\renamed.txt") -eq 'saved' }
Check "Windows' own bookkeeping stays off the share" { -not (Get-ChildItem $source -Force -Filter 'System Volume*') }

Get-Content "$data\neardisk.log"
$uninstall = Start-Process "$env:ProgramFiles\NearDisk\unins000.exe" '/VERYSILENT /SUPPRESSMSGBOXES' -Wait -PassThru
if ($uninstall.ExitCode) { throw "Uninstall failed with code $($uninstall.ExitCode)" }
Check 'the drive is gone' { -not (Test-Path N:\) }
Check 'the scheduled task is gone' { -not (Get-ScheduledTask NearDisk -ErrorAction SilentlyContinue) }
Check 'the programs are gone' { -not (Test-Path "$env:ProgramFiles\NearDisk") }
Check 'the settings and index are gone' { -not (Test-Path $data) }
Check 'the files on the share are still there' { (Get-ChildItem $source -Recurse -File).Count -gt 30 }
exit 0
