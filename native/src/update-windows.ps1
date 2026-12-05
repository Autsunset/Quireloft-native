$ErrorActionPreference = 'Stop'
$stage = $env:QUIRELOFT_UPDATE_STAGE
$target = $env:QUIRELOFT_UPDATE_TARGET
$installer = $null
try {
    if ([int]$env:QUIRELOFT_OLD_PROCESS -gt 0) {
        $parent = Get-Process -Id ([int]$env:QUIRELOFT_OLD_PROCESS) -ErrorAction SilentlyContinue
        if ($parent -and !$parent.WaitForExit(60000)) { throw 'The old process did not exit.' }
    }
    if ((Get-Item -LiteralPath $stage).Length -ne [long]$env:QUIRELOFT_UPDATE_SIZE -or
        (Get-FileHash -LiteralPath $stage -Algorithm SHA256).Hash -ne $env:QUIRELOFT_UPDATE_DIGEST) {
        throw 'Update verification failed.'
    }
    if ($env:QUIRELOFT_UPDATE_INSTALLER -eq '1') {
        $folder = [IO.Path]::GetDirectoryName($target)
        $installer = "$stage.exe"
        [IO.File]::Move($stage, $installer)
        $info = New-Object Diagnostics.ProcessStartInfo
        $info.FileName = $installer
        # NSIS consumes the entire remainder after its final /D= argument.
        $info.Arguments = "/S /ACCEPTLICENSE=1 /D=$folder"
        $info.UseShellExecute = $false
        $process = [Diagnostics.Process]::Start($info)
        $process.WaitForExit()
        if ($process.ExitCode -ne 0) { throw "Installer exited with code $($process.ExitCode)." }
    } else {
        $backup = "$stage.previous"
        [IO.File]::Replace($stage, $target, $backup)
        Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue
    }
} catch {
    $env:QUIRELOFT_UPDATE_ERROR = $_.Exception.Message
} finally {
    Remove-Item -LiteralPath $stage -Force -ErrorAction SilentlyContinue
    if ($installer) { Remove-Item -LiteralPath $installer -Force -ErrorAction SilentlyContinue }
}
Start-Process -FilePath $target
