<#
Exchanges files between a Windows zipline-cli and a Linux zipline-cli that runs in WSL.

Both directions are tried with a server on each side, so each program sends, fetches and serves.
The SHA-256 checksums of all files are compared, and the speeds are printed.

The WSL distribution needs bash and the usual GNU tools. -OpenFirewall adds a firewall rule for the
Windows program while the script runs. It needs administrator rights and is meant for CI computers.
This file is plain ASCII, because Windows PowerShell 5.1 does not read UTF-8 without a mark.
#>
param(
    [Parameter(Mandatory)] [string] $WindowsCli,
    [Parameter(Mandatory)] [string] $LinuxCli,
    [string] $Distribution = '',
    [int] $BigFileMB = 300,
    [int] $WindowsPort = 47811,
    [int] $LinuxPort = 47812,
    [switch] $OpenFirewall
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2
$env:WSL_UTF8 = '1'

$WindowsCli = (Resolve-Path -LiteralPath $WindowsCli).ProviderPath
$LinuxCli = (Resolve-Path -LiteralPath $LinuxCli).ProviderPath
$wsl = (Get-Command wsl.exe).Source
$work = Join-Path ([IO.Path]::GetTempPath()) ('zipline-interop-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
$utf8 = New-Object Text.UTF8Encoding $false
$speeds = New-Object Collections.Generic.List[object]
$servers = @()
$linuxDir = $null
$rule = $null

function Write-Step([string] $Text) { Write-Host "`n== $Text" }

# Puts an argument into quotes the way Windows programs expect it.
function Format-Argument([string] $Text) {
    if ($Text -and $Text -notmatch '[\s"]') { return $Text }
    '"' + ($Text -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
}

# Runs a program to its end and returns its exit code, output and duration.
function Invoke-Program([string] $File, [string[]] $Arguments, [hashtable] $Environment = @{}, [int] $Seconds = 600) {
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $File
    $info.Arguments = ($Arguments | ForEach-Object { Format-Argument $_ }) -join ' '
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = $utf8
    $info.StandardErrorEncoding = $utf8
    foreach ($name in $Environment.Keys) { $info.EnvironmentVariables[$name] = $Environment[$name] }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($info)
    $out = $process.StandardOutput.ReadToEndAsync()
    $err = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($Seconds * 1000)) {
        $process.Kill()
        throw "Still running after $Seconds seconds: $File $($info.Arguments)"
    }
    $clock.Stop()
    # The progress display uses carriage returns; only the last state of each line matters.
    $lines = @(($out.Result + "`n" + $err.Result) -split "`n" | ForEach-Object { ($_.Trim() -split "`r")[-1].Trim() } | Where-Object { $_ })
    [pscustomobject]@{ Code = $process.ExitCode; Text = $lines -join "`n"; Seconds = $clock.Elapsed.TotalSeconds }
}

function Get-WslArguments([string[]] $Command) {
    $where = @()
    if ($Distribution) { $where = @('-d', $Distribution) }
    # --exec starts the program without a shell in between that would read the arguments again.
    $where + @('--exec') + $Command
}

# Runs a command of interop.sh in Linux. Without -Try, an exit code other than 0 is an error.
function Invoke-Linux([string[]] $Command, [int] $Seconds = 600, [switch] $Try) {
    $result = Invoke-Program $wsl (Get-WslArguments (@('bash', $script:linuxScript) + $Command)) @{} $Seconds
    if ($result.Code -ne 0 -and -not $Try) { throw "In Linux, '$($Command -join ' ')' failed:`n$($result.Text)" }
    $result
}

function ConvertTo-LinuxPath([string] $Path) {
    $result = Invoke-Program $wsl (Get-WslArguments @('wslpath', '-a', '-u', $Path.Replace('\', '/')))
    if ($result.Code -ne 0) { throw "WSL does not work or cannot reach ${Path}:`n$($result.Text)" }
    $result.Text
}

function New-RandomFile([string] $Path, [long] $Size) {
    $stream = [IO.File]::Create($Path)
    try {
        $buffer = New-Object byte[] 1MB
        while ($Size -gt 0) {
            $random.GetBytes($buffer)
            $part = [int] [Math]::Min($Size, $buffer.Length)
            $stream.Write($buffer, 0, $part)
            $Size -= $part
        }
    } finally { $stream.Dispose() }
}

# Makes the same kind of folder as "tree" in interop.sh.
function New-Tree([string] $Dir, [int] $MB) {
    $null = [IO.Directory]::CreateDirectory($Dir)
    foreach ($i in 1..600) {
        $folder = [IO.Path]::Combine($Dir, 'small', "$($i % 7)", "$($i % 5)")
        $null = [IO.Directory]::CreateDirectory($folder)
        $bytes = New-Object byte[] ($i * 53)
        $random.GetBytes($bytes)
        [IO.File]::WriteAllBytes("$folder\file $i.bin", $bytes)
    }
    $null = [IO.Directory]::CreateDirectory("$Dir\empty folder")
    $null = [IO.Directory]::CreateDirectory("$Dir\empty files")
    foreach ($i in 1..20) { [IO.File]::WriteAllBytes("$Dir\empty files\$i", (New-Object byte[] 0)) }
    # German, Japanese and Russian words and an emoji.
    $german = "Stra$([char] 0xDF)e $([char] 0xC4)pfel"
    $japanese = -join [char[]] (0x65E5, 0x672C, 0x8A9E)
    $russian = -join [char[]] (0x041F, 0x0440, 0x0438, 0x0432, 0x0435, 0x0442)
    $null = [IO.Directory]::CreateDirectory("$Dir\$german\$japanese\$russian")
    [IO.File]::WriteAllText("$Dir\$german\$german.txt", 'umlauts')
    [IO.File]::WriteAllText("$Dir\$german\$japanese\$japanese.txt", 'kanji')
    [IO.File]::WriteAllText("$Dir\$german\$japanese\$russian\$([char]::ConvertFromUtf32(0x1F680)).txt", 'emoji')
    New-RandomFile "$Dir\big.bin" ($MB * 1MB)
}

# Lists all files with their checksums and all folders, in the same form as "manifest" in interop.sh.
function Get-WindowsManifest([string] $Dir) {
    if (-not (Test-Path -LiteralPath $Dir)) { throw "$Dir did not arrive" }
    $sha = [Security.Cryptography.SHA256]::Create()
    foreach ($path in [IO.Directory]::GetDirectories($Dir, '*', 'AllDirectories')) {
        'folder  .' + $path.Substring($Dir.Length).Replace('\', '/')
    }
    foreach ($path in [IO.Directory]::GetFiles($Dir, '*', 'AllDirectories')) {
        $stream = [IO.File]::OpenRead($path)
        try { $hash = [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '').ToLowerInvariant() } finally { $stream.Dispose() }
        "$hash  ." + $path.Substring($Dir.Length).Replace('\', '/')
    }
}

function Get-LinuxManifest([string] $Dir) { (Invoke-Linux @('manifest', $Dir)).Text -split "`n" }

function Assert-Same([string[]] $Expected, [string[]] $Actual, [string] $What) {
    $want = New-Object Collections.Generic.HashSet[string] (, $Expected)
    $have = New-Object Collections.Generic.HashSet[string] (, $Actual)
    $missing = @($Expected | Where-Object { -not $have.Contains($_) })
    $extra = @($Actual | Where-Object { -not $want.Contains($_) })
    if ($missing.Count -or $extra.Count) {
        $show = @($missing | Select-Object -First 10 | ForEach-Object { "  expected: $_" }) + @($extra | Select-Object -First 10 | ForEach-Object { "  found:    $_" })
        throw "${What}: $($missing.Count) entries are missing or different, $($extra.Count) are not expected.`n$($show -join "`n")"
    }
    Write-Host "ok: ${What}: $($Expected.Count) files and folders are identical"
}

function Add-Speed([string] $Name, $Result, [long] $Bytes) {
    if ($Result.Code -ne 0) { throw "$Name failed with exit code $($Result.Code):`n$($Result.Text)" }
    $speeds.Add([pscustomobject]@{
            Transfer = $Name
            MB = [Math]::Round($Bytes / 1MB)
            Seconds = [Math]::Round($Result.Seconds, 2)
            'MB/s' = [Math]::Round($Bytes / 1MB / $Result.Seconds)
        })
    Write-Host $Result.Text
}

function Assert-Refused([string] $Name, $Result) {
    if ($Result.Code -eq 0) { throw "${Name}: a wrong code was accepted" }
    if ($Result.Text -notmatch 'code is wrong') { throw "${Name}: a wrong code gave another error:`n$($Result.Text)" }
    Write-Host "ok: ${Name}: a wrong code is refused"
}

# Starts a server in the background and waits until it says that it is ready.
function Start-Server([string] $Name, [string] $File, [string[]] $Arguments) {
    $out = Join-Path $work "$Name.txt"
    $process = Start-Process -FilePath $File -ArgumentList (($Arguments | ForEach-Object { Format-Argument $_ }) -join ' ') `
        -RedirectStandardOutput $out -RedirectStandardError "$out.err" -NoNewWindow -PassThru
    $script:servers += [pscustomobject]@{ Name = $Name; Process = $process; Out = $out }
    foreach ($try in 1..150) {
        if ((Test-Path $out) -and (Select-String -LiteralPath $out -Pattern 'Press Ctrl+C' -SimpleMatch -Quiet)) { return }
        if ($process.HasExited) { throw "The $Name ended by itself. Its output is below." }
        Start-Sleep -Milliseconds 200
    }
    throw "The $Name was not ready after 30 seconds. Its output is below."
}

function Test-WindowsReaches([string] $Address, [int] $Port) {
    $client = New-Object Net.Sockets.TcpClient
    try { $client.ConnectAsync($Address, $Port).Wait(5000) -and $client.Connected } catch { $false } finally { $client.Dispose() }
}

$random = [Security.Cryptography.RandomNumberGenerator]::Create()
$failed = $false
try {
    Write-Step 'Preparing'
    foreach ($name in 'share', 'fetched', 'nothing', 'config') { $null = [IO.Directory]::CreateDirectory("$work\$name") }
    $linuxScript = ConvertTo-LinuxPath "$PSScriptRoot\interop.sh"
    $linuxDir = (Invoke-Linux @('prepare', (ConvertTo-LinuxPath $LinuxCli))).Text
    Write-Host "Windows folder $work, Linux folder $linuxDir"

    New-Tree "$work\share\from-windows" $BigFileMB
    $null = Invoke-Linux @('tree', "$linuxDir/share/from-linux", "$BigFileMB")
    $windowsFiles = @(Get-WindowsManifest "$work\share\from-windows")
    $linuxFiles = @(Get-LinuxManifest "$linuxDir/share/from-linux")
    $windowsBytes = (Get-ChildItem -LiteralPath "$work\share\from-windows" -Recurse -File | Measure-Object Length -Sum).Sum
    # The big file, the 600 small files and a few bytes of text.
    $linuxBytes = $BigFileMB * 1MB + 53 * 600 * 601 / 2

    $alphabet = '23456789ABCDEFGHJKLMNPQRSTUVWXYZ'.ToCharArray()
    $code = (1..4 | ForEach-Object { -join (1..5 | ForEach-Object { $alphabet | Get-Random }) }) -join '-'
    # Another valid code: only the first character differs.
    $first = if ($code[0] -eq '2') { '3' } else { '2' }
    $wrong = $first + $code.Substring(1)
    $right = @{ ZIPLINE_CONFIG = "$work\config"; ZIPLINE_FROM_PASSWORD = $code; ZIPLINE_TO_PASSWORD = $code }

    Write-Step 'Starting both servers'
    if ($OpenFirewall) {
        $rule = New-NetFirewallRule -DisplayName "Zipline interop test $WindowsPort" -Direction Inbound -Action Allow -Program $WindowsCli -Protocol TCP -LocalPort $WindowsPort
    }
    $env:ZIPLINE_CODE = $code
    $env:ZIPLINE_CONFIG = "$work\config"
    Start-Server 'Windows server' $WindowsCli @('share', "$work\share", '--writable', '--port', "$WindowsPort")
    Start-Server 'Linux server' $wsl (Get-WslArguments @('bash', $linuxScript, 'serve', $linuxDir, "$LinuxPort", $code))

    # WSL has several kinds of networks, so the first address that answers is used. The direct
    # addresses come first, because 127.0.0.1 may lead through a slower relay.
    $mode = (Invoke-Program $wsl (Get-WslArguments @('wslinfo', '--networking-mode'))).Text
    $candidates = @((Invoke-Program $wsl (Get-WslArguments @('hostname', '-I'))).Text -split '\s+' | Where-Object { $_ -match '^[\d.]+$' }) + '127.0.0.1'
    $linuxAddress = $candidates | Where-Object { Test-WindowsReaches $_ $LinuxPort } | Select-Object -First 1
    if (-not $linuxAddress) { throw "Windows cannot reach the Linux server at $($candidates -join ', ') port $LinuxPort (WSL network: $mode)" }

    $own = @([Net.Dns]::GetHostAddresses([Net.Dns]::GetHostName()) | Where-Object { $_.AddressFamily -eq 'InterNetwork' } | ForEach-Object { "$_" })
    $candidates = @(@((Invoke-Linux @('windows_address')).Text) + $own + '127.0.0.1' | Where-Object { $_ })
    $windowsAddress = $candidates | Where-Object { (Invoke-Linux @('reaches', $_, "$WindowsPort") -Try).Code -eq 0 } | Select-Object -First 1
    if (-not $windowsAddress) { throw "Linux cannot reach the Windows server at $($candidates -join ', ') port $WindowsPort (WSL network: $mode). Is the firewall open?" }

    $toLinux = "zipline://${linuxAddress}:$LinuxPort"
    $toWindows = "zipline://${windowsAddress}:$WindowsPort"
    Write-Host "WSL network: $mode. Linux server: $toLinux. Windows server: $toWindows."

    Write-Step 'The Windows program sends to the Linux server'
    Add-Speed 'Windows client sends to Linux' (Invoke-Program $WindowsCli @('copy', "$work\share\from-windows", "$toLinux/") $right) $windowsBytes
    Assert-Same $windowsFiles (Get-LinuxManifest "$linuxDir/share/from-windows") 'Windows client sends to Linux'

    Write-Step 'The Windows program fetches from the Linux server'
    Add-Speed 'Windows client fetches from Linux' (Invoke-Program $WindowsCli @('copy', "$toLinux/from-linux", "$work\fetched") $right) $linuxBytes
    Assert-Same $linuxFiles (Get-WindowsManifest "$work\fetched\from-linux") 'Windows client fetches from Linux'

    Write-Step 'The Linux program sends to the Windows server'
    Add-Speed 'Linux client sends to Windows' (Invoke-Linux @('copy', $linuxDir, $code, "$linuxDir/share/from-linux", "$toWindows/") -Try) $linuxBytes
    Assert-Same $linuxFiles (Get-WindowsManifest "$work\share\from-linux") 'Linux client sends to Windows'

    Write-Step 'The Linux program fetches from the Windows server'
    Add-Speed 'Linux client fetches from Windows' (Invoke-Linux @('copy', $linuxDir, $code, "$toWindows/from-windows", "$linuxDir/fetched") -Try) $windowsBytes
    Assert-Same $windowsFiles (Get-LinuxManifest "$linuxDir/fetched/from-windows") 'Linux client fetches from Windows'

    Write-Step 'Wrong codes'
    $bad = @{ ZIPLINE_CONFIG = "$work\config"; ZIPLINE_FROM_PASSWORD = $wrong; ZIPLINE_TO_PASSWORD = $wrong }
    Assert-Refused 'Windows client, Linux server' (Invoke-Program $WindowsCli @('copy', "$toLinux/from-linux", "$work\nothing") $bad 60)
    Assert-Refused 'Linux client, Windows server' (Invoke-Linux @('copy', $linuxDir, $wrong, "$toWindows/from-windows", "$linuxDir/nothing") 60 -Try)
    if (Get-ChildItem -LiteralPath "$work\nothing") { throw 'Files arrived in spite of a wrong code' }

    Write-Step 'Speed'
    $table = ($speeds | Format-Table -AutoSize | Out-String).Trim()
    Write-Host $table
    if (Test-Path env:GITHUB_STEP_SUMMARY) {
        $fence = '```'
        [IO.File]::AppendAllText($env:GITHUB_STEP_SUMMARY, "### Speed between Windows and Linux`n`n$fence`n$table`n$fence`n", $utf8)
    }

    Write-Step 'Linux to Linux in the same WSL'
    $smoke = Invoke-Program $wsl (Get-WslArguments @('bash', (ConvertTo-LinuxPath "$PSScriptRoot\smoke.sh"), "$linuxDir/zipline-cli"))
    Write-Host $smoke.Text
    if ($smoke.Code -ne 0) { throw 'The Linux to Linux test failed, see above' }
    Write-Host "`nEverything passed."
} catch {
    $failed = $true
    Write-Host "`nFAILED: $($_.Exception.Message)" -ForegroundColor Red
    Write-Host $_.ScriptStackTrace
    foreach ($server in $servers) {
        Write-Host "`n--- output of the $($server.Name) ---"
        # The code in it is only valid for this test.
        Get-Content -LiteralPath $server.Out, "$($server.Out).err" -ErrorAction SilentlyContinue | Write-Host
    }
} finally {
    # Cleaning up must not hide the result of the test.
    $ErrorActionPreference = 'Continue'
    Remove-Item env:ZIPLINE_CODE, env:ZIPLINE_CONFIG -ErrorAction SilentlyContinue
    try { if ($linuxDir) { $null = Invoke-Linux @('cleanup', $linuxDir) 60 } } catch { Write-Host "Cleaning up in Linux: $($_.Exception.Message)" }
    foreach ($server in $servers) {
        if (-not $server.Process.HasExited) { Stop-Process -Id $server.Process.Id -Force -ErrorAction SilentlyContinue }
        $null = $server.Process.WaitForExit(5000)
    }
    if ($rule) { $rule | Remove-NetFirewallRule }
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}
if ($failed) { exit 1 }
