# Samples the drive process and the disk every 2 seconds into a CSV until the stop file appears. Read-only.
param([string]$Out,[string]$Stop,[int]$Disk=1)
'time,cpu_percent_of_one_core,memory_mb,disk_read_mb_s,disk_write_mb_s,disk_queue,pc_cpu_percent'|Set-Content -Encoding ascii $Out
while(!(Test-Path $Stop)){
 $p=@(Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "Name LIKE 'hfsbridge%' AND NOT Name LIKE 'hfsbridge-tray%'")
 $d=Get-CimInstance Win32_PerfFormattedData_PerfDisk_PhysicalDisk|?{$_.Name -like "$Disk*"}|select -First 1
 $c=Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'"
 $cpu=($p|Measure-Object PercentProcessorTime -Sum).Sum; $m=($p|Measure-Object WorkingSetPrivate -Sum).Sum
 $row=@([DateTimeOffset]::Now.ToUnixTimeSeconds(),$cpu,[int]($m/1MB),[math]::Round($d.DiskReadBytesPersec/1MB,1),[math]::Round($d.DiskWriteBytesPersec/1MB,1),$d.CurrentDiskQueueLength,$c.PercentProcessorTime)
 ($row|%{([double]$_).ToString([Globalization.CultureInfo]::InvariantCulture)}) -join ','|Add-Content -Encoding ascii $Out
 Start-Sleep -Milliseconds 1500
}
