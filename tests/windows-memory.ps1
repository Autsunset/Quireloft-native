param(
    [string]$Label = 'Quireloft',
    [int]$AppProcessId = 0,
    [string]$CsvPath
)
$ErrorActionPreference = 'Stop'
$all = @(Get-CimInstance Win32_Process -Property Name,ProcessId,ParentProcessId,CommandLine,CreationDate)
$roots = @($all | Where-Object { $_.Name -in @('quireloft.exe', 'quireloft-native.exe') -and (!$AppProcessId -or $_.ProcessId -eq $AppProcessId) })
if (!$roots.Count) { throw 'Open Quireloft first, then run this script.' }
$perf = @{}
Get-CimInstance Win32_PerfFormattedData_PerfProc_Process | ForEach-Object { $perf[[int]$_.IDProcess] = $_ }
$rows = foreach ($root in $roots) {
    $seen = @{}
    $queue = [Collections.Queue]::new()
    $queue.Enqueue($root)
    while ($queue.Count) {
        $item = $queue.Dequeue()
        $id = [int]$item.ProcessId
        if ($seen.ContainsKey($id)) { continue }
        $seen[$id] = $true
        foreach ($child in $all) {
            if ($child.ParentProcessId -eq $id -and $child.CreationDate -ge $item.CreationDate) { $queue.Enqueue($child) }
        }
        $sample = $perf[$id]
        if (!$sample) { continue }
        $role = $item.Name
        if ($item.Name -eq 'msedgewebview2.exe') {
            $role = 'WebView2 browser'
            if ($item.CommandLine -match '--type=([^\s"]+)') { $role = "WebView2 $($Matches[1])" }
        }
        [pscustomobject]@{
            Label = $Label; HostPID = $root.ProcessId; PID = $id; Role = $role
            PrivateWorkingSetMiB = [math]::Round($sample.WorkingSetPrivate / 1MB, 1)
            PrivateCommitMiB = [math]::Round($sample.PrivateBytes / 1MB, 1)
        }
    }
}
$rows | Format-Table -AutoSize
$sum = ($rows | Measure-Object PrivateWorkingSetMiB -Sum).Sum
Write-Output ("Total private working set: {0:N1} MiB" -f $sum)
if ($CsvPath) { $rows | Export-Csv -LiteralPath $CsvPath -NoTypeInformation -Encoding UTF8 -Append }
