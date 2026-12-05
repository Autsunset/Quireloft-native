$ErrorActionPreference = 'Stop'
$windowsPowerShell = Join-Path $env:SystemRoot 'System32/WindowsPowerShell/v1.0/powershell.exe'
$worker = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot '../native/src/update-windows.ps1')
$work = Join-Path ([IO.Path]::GetTempPath()) ("quireloft-update-" + [guid]::NewGuid())
$previous = @{}
try {
    New-Item -ItemType Directory -Path $work | Out-Null
    $target = Join-Path $work 'quireloft-native.exe'
    $stage = Join-Path $work 'stage'
    $environment = @{
        QUIRELOFT_OLD_PROCESS = '0'
        QUIRELOFT_UPDATE_STAGE = $stage
        QUIRELOFT_UPDATE_TARGET = $target
        QUIRELOFT_UPDATE_INSTALLER = '0'
    }
    foreach ($name in (@($environment.Keys) + @('QUIRELOFT_UPDATE_SIZE', 'QUIRELOFT_UPDATE_DIGEST'))) {
        $previous[$name] = [Environment]::GetEnvironmentVariable($name)
    }
    foreach ($name in $environment.Keys) {
        [Environment]::SetEnvironmentVariable($name, $environment[$name])
    }
    Copy-Item (Join-Path $env:SystemRoot 'System32/cmd.exe') $target
    $oldDigest = (Get-FileHash -LiteralPath $target).Hash
    $new = Join-Path $work 'replacement.exe'
    Copy-Item (Join-Path $env:SystemRoot 'System32/cmd.exe') $new
    # The PE overlay is ignored by the loader and makes the fixtures distinct.
    Add-Content -LiteralPath $new -Value 'Quireloft replacement test'
    Copy-Item $new $stage
    $digest = (Get-FileHash -LiteralPath $stage).Hash
    $env:QUIRELOFT_UPDATE_SIZE = (Get-Item -LiteralPath $stage).Length
    $env:QUIRELOFT_UPDATE_DIGEST = ('0' * 64)
    # Wait for the restarted process to close before inspecting and removing the fixture.
    $script = $worker.Replace('Start-Process -FilePath $target', 'Start-Process -FilePath $target -ArgumentList $env:QUIRELOFT_TEST_ARGS -Wait')
    $previous['QUIRELOFT_TEST_ARGS'] = $env:QUIRELOFT_TEST_ARGS
    $env:QUIRELOFT_TEST_ARGS = '/c exit'
    & $windowsPowerShell -NoProfile -NonInteractive -Command $script
    if ($LASTEXITCODE -ne 0 -or (Get-FileHash -LiteralPath $target).Hash -ne $oldDigest) {
        throw 'A corrupted update changed the original executable.'
    }
    Copy-Item $new $stage
    $env:QUIRELOFT_UPDATE_DIGEST = $digest
    & $windowsPowerShell -NoProfile -NonInteractive -Command $script
    if ($LASTEXITCODE -ne 0 -or (Get-FileHash -LiteralPath $target).Hash -ne $digest) {
        throw 'A verified update did not replace the original executable.'
    }
    if ((Test-Path -LiteralPath $stage) -or (Test-Path -LiteralPath "$stage.previous")) {
        throw 'The update helper left a staged or backup executable behind.'
    }
    Write-Output 'The Windows update helper rejected the invalid digest and applied the verified replacement.'
} finally {
    foreach ($name in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($name, $previous[$name])
    }
    if (Test-Path -LiteralPath $work) {
        Remove-Item -LiteralPath $work -Recurse -Force
    }
}
