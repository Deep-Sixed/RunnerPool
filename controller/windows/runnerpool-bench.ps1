# RunnerPool benchmark wrapper on the Windows host. Start and stop one benchmark:
#   runnerpool-bench.ps1 -Action start -Tag w2-matrix -Workers 2 [-Kind container|vm]
#   (dispatch the benchmark workflow, wait for it to finish)
#   runnerpool-bench.ps1 -Action stop  -Tag w2-matrix -RunId 1234567890
# start: Windows sampler (one-off scheduled task), WSL sampler, and the autoscaler with
#        -Workers as its maximum. stop: ends all three, prints the WSL report (jobs, host
#        metrics, worker lifecycle, residue) and the Windows thermal summary.
param([Parameter(Mandatory)][ValidateSet('start', 'stop')][string]$Action,
      [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9._=-]+$')][string]$Tag,
      [ValidateRange(1, 4)][int]$Workers = 1, [string]$RunId,
      [ValidateSet('container', 'vm')][string]$Kind = 'container',
      [string]$Distro = 'omnilink-ci', [string]$Dir = 'C:\Users\Public\runnerpool')
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Dir | Out-Null
$csv = Join-Path $Dir "thermal-$Tag.csv"; $stop = Join-Path $Dir "stop-$Tag"; $task = "RunnerPool sampler $Tag"
function Invoke-RunnerPool { & wsl.exe -d $Distro -u root -e nsenter --target 1 --mount -- /usr/local/sbin/runnerpool @args }

if ($Action -eq 'start') {
  Remove-Item -Force -ErrorAction SilentlyContinue $stop
  $a = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -ExecutionPolicy Bypass -File `"$Dir\runnerpool-winsample.ps1`" -Out `"$csv`" -StopFile `"$stop`""
  $p = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType S4U -RunLevel Limited
  $s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Hours 5) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
  Register-ScheduledTask -TaskName $task -Action $a -Principal $p -Settings $s -Force | Out-Null
  Start-ScheduledTask -TaskName $task
  Invoke-RunnerPool sample $Tag
  & wsl.exe -d $Distro -u root -e systemd-run --quiet --unit "rp-autoscale-$Tag" --collect /usr/local/sbin/runnerpool autoscale $Workers 300 $Kind
  "started: Windows sampler, WSL sampler, autoscale kind=$Kind max=$Workers (tag $Tag)"
} else {
  if (-not $RunId) { throw '-RunId is required for stop' }
  # The autoscaler may already have exited after its idle timeout; systemctl's "not loaded"
  # message must not abort the stop (PowerShell 5.1 turns native stderr into errors).
  $ErrorActionPreference = 'Continue'
  New-Item -ItemType File -Force $stop | Out-Null
  & wsl.exe -d $Distro -u root -e sh -c "systemctl stop rp-autoscale-$Tag.service 2>/dev/null; true"
  Invoke-RunnerPool reap | Out-Null
  # microVM workers normally exit with their job; stop any that are still running.
  Invoke-RunnerPool stop-vms | Out-Null
  Invoke-RunnerPool sample-stop $Tag
  Start-Sleep 6
  Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
  Invoke-RunnerPool report $Tag $RunId
  ''; '## Windows (thermal and CPU, 5 s samples)'; ''
  $rows = Import-Csv $csv
  if ($rows) {
    $n = { param($f) $rows | ForEach-Object { [double]$_.$f } | Measure-Object -Average -Maximum -Minimum }
    $t = & $n temp_c; $l = & $n passive_limit_pct; $p = & $n perf_pct; $f = & $n freq_mhz
    "| metric | mean | peak/min |"; "|---|---|---|"
    "| CPU temperature C | {0:N1} | {1:N1} |" -f $t.Average, $t.Maximum
    "| passive limit % (below 100 = throttling) | {0:N0} | min {1:N0} |" -f $l.Average, $l.Minimum
    "| processor performance % | {0:N1} | min {1:N1} |" -f $p.Average, $p.Minimum
    "| frequency MHz | {0:N0} | min {1:N0} |" -f $f.Average, $f.Minimum
    ''; "samples: $($rows.Count); throttled samples: $(($rows | Where-Object { [double]$_.passive_limit_pct -lt 100 }).Count); on battery: $(($rows | Where-Object { $_.on_ac -eq '0' }).Count)"
  } else { 'no Windows samples' }
}
