# RunnerPool Windows-side sampler: every 5 s, CPU temperature, thermal throttling, processor
# performance and frequency, utility and power source, to CSV. Needs no admin rights
# (performance counters). Stops when the stop file appears or after -MaxHours.
#   -Out      CSV path
#   -StopFile path whose existence ends sampling
param([Parameter(Mandatory)][string]$Out, [Parameter(Mandatory)][string]$StopFile, [double]$MaxHours = 4)
$counters = '\Thermal Zone Information(*)\Temperature', '\Thermal Zone Information(*)\% Passive Limit',
            '\Processor Information(_Total)\% Processor Performance', '\Processor Information(_Total)\Processor Frequency',
            '\Processor Information(_Total)\% Processor Utility'
'ts,temp_c,passive_limit_pct,perf_pct,freq_mhz,utility_pct,on_ac' | Set-Content -Encoding ascii $Out
$end = (Get-Date).AddHours($MaxHours)
while (-not (Test-Path $StopFile) -and (Get-Date) -lt $end) {
  $v = @{}
  foreach ($s in (Get-Counter $counters -ErrorAction SilentlyContinue).CounterSamples) {
    $k = ($s.Path -split '\\')[-1]
    # Several thermal zones: keep the hottest temperature and the lowest passive limit.
    if ($k -eq 'temperature') { $c = $s.CookedValue - 273.15; if (-not $v[$k] -or $c -gt $v[$k]) { $v[$k] = $c } }
    elseif ($k -eq '% passive limit') { if ($null -eq $v[$k] -or $s.CookedValue -lt $v[$k]) { $v[$k] = $s.CookedValue } }
    else { $v[$k] = $s.CookedValue }
  }
  $ac = [int]((Get-CimInstance Win32_Battery -ErrorAction SilentlyContinue).BatteryStatus -eq 2)
  '{0},{1:N1},{2:N0},{3:N1},{4:N0},{5:N1},{6}' -f (Get-Date).ToUniversalTime().ToString('s'), $v['temperature'],
    $v['% passive limit'], $v['% processor performance'], $v['processor frequency'], $v['% processor utility'], $ac |
    Add-Content -Encoding ascii $Out
  Start-Sleep 4
}
