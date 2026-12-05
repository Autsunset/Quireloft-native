param(
    [Parameter(Mandatory)]
    [string]$Package
)

$ErrorActionPreference = 'Stop'
$packagePath = (Resolve-Path -LiteralPath $Package).Path
$exe = Join-Path $packagePath 'quireloft-native.exe'
if (!(Test-Path -LiteralPath $exe -PathType Leaf)) { throw "Missing executable: $exe" }

# Select by extension since the package contains one sample of each type.
$samples = @(Get-ChildItem -LiteralPath $packagePath -Directory |
    Get-ChildItem -File | Where-Object Extension -In '.xlsx', '.pdf' | Sort-Object Extension)
if ($samples.Count -ne 2 -or $samples[0].Extension -ne '.pdf' -or $samples[1].Extension -ne '.xlsx') {
    throw 'Expected one PDF and one XLSX sample in the extracted package.'
}

function Start-Sample($File) {
    Start-Process -FilePath $exe -ArgumentList ('"{0}"' -f $File.FullName) -PassThru
}

function Get-ComparablePath([string]$Path) {
    # Rust canonicalizes Windows paths to extended drive or UNC paths.
    if ($Path.StartsWith('\\?\UNC\')) { return '\\' + $Path.Substring(8) }
    if ($Path.StartsWith('\\?\')) { return $Path.Substring(4) }
    return $Path
}

$state = Join-Path ([IO.Path]::GetTempPath()) ("quireloft-native-" + [guid]::NewGuid())
$previousAppData = $env:LOCALAPPDATA
$primary = $null
$forwarder = $null
try {
    New-Item -ItemType Directory -Path $state | Out-Null
    $env:LOCALAPPDATA = $state
    $primary = Start-Sample $samples[1]
    $ready = $false
    $wait = [Diagnostics.Stopwatch]::StartNew()
    while ($wait.Elapsed.TotalSeconds -lt 30) {
        $primary.Refresh()
        if ($primary.HasExited) { throw "Application exited during launch: $($primary.ExitCode)" }
        if ($primary.MainWindowHandle -ne [IntPtr]::Zero -and $primary.MainWindowTitle -like '*Quireloft Native*') {
            $ready = $true
            break
        }
        Start-Sleep -Milliseconds 100
    }
    if (!$ready) { throw 'Native window did not open.' }

    $forwarder = Start-Sample $samples[0]
    if (!$forwarder.WaitForExit(15000) -or $forwarder.ExitCode -ne 0) {
        throw 'The second launch did not forward to the first process.'
    }
    $primary.Refresh()
    if ($primary.HasExited) { throw 'The original application is no longer running.' }

    $appProcesses = @($primary.Id)
    $processes = @(Get-CimInstance Win32_Process -Property Name,ProcessId,ParentProcessId)
    do {
        $children = @($processes | Where-Object {
            $_.ParentProcessId -in $appProcesses -and $_.ProcessId -notin $appProcesses
        })
        $appProcesses += @($children | ForEach-Object ProcessId)
        if ($children.Name -contains 'msedgewebview2.exe') { throw 'Detected a WebView2 child process.' }
    } while ($children.Count)
    Write-Output ('Working set at the open window: {0:N1} MiB, private bytes: {1:N1} MiB' -f
        ($primary.WorkingSet64 / 1MB), ($primary.PrivateMemorySize64 / 1MB))

    $wait.Restart()
    while (!$primary.HasExited -and $wait.Elapsed.TotalSeconds -lt 30) {
        $primary.Refresh()
        [void]$primary.CloseMainWindow()
        if ($primary.WaitForExit(250)) { break }
    }
    if (!$primary.HasExited -or $primary.ExitCode -ne 0) { throw 'Native window did not close normally.' }

    $session = Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $state 'Quireloft/workspace.json') |
        ConvertFrom-Json
    $savedPaths = @($session.tabs | ForEach-Object { Get-ComparablePath $_.path } | Sort-Object)
    $samplePaths = @($samples | ForEach-Object { Get-ComparablePath $_.FullName } | Sort-Object)
    if ($savedPaths.Count -ne $samplePaths.Count -or (Compare-Object $samplePaths $savedPaths)) {
        throw "Both sample tabs were not saved: $savedPaths"
    }
    Write-Output 'Native window opened, forwarded file, and saved both sample tabs.'
} finally {
    foreach ($process in @($forwarder, $primary)) {
        if ($process -and !$process.HasExited) {
            Stop-Process -Id $process.Id -ErrorAction SilentlyContinue
            [void]$process.WaitForExit(5000)
        }
    }
    $env:LOCALAPPDATA = $previousAppData
    if (Test-Path -LiteralPath $state) { Remove-Item -LiteralPath $state -Recurse -Force }
}
