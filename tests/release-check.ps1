# The last check of a new version on a real drive. EVERYTHING ON THE DRIVE MAY BE LOST.
# Run as administrator: installs the package, writes and reads large and many files,
# interrupts saves on purpose, checks every file, lists them for the Mac and ejects.
param([Parameter(Mandatory)][string]$Letter,[int]$Rounds=8,[int]$Scale=750,[switch]$KeepInstalled)
$ErrorActionPreference='Stop'
$root=Split-Path $PSScriptRoot; $out="$root\local\release"; New-Item -ItemType Directory -Force $out|Out-Null
Start-Transcript -Force "$out\release-check.log"|Out-Null
try{
 $py=(Get-ChildItem "$env:ProgramFiles\Python3*\python.exe"|Select-Object -Last 1).FullName
 $x="$env:ProgramFiles\HFSBridge\hfsbridge.exe"; $state="$out\state.json"
 function Wait-Drive{ for($i=0;$i -lt 120;$i++){ if((& $x ask HFSBridge list) -match "^$Letter`twrite`t" -and (Test-Path "${Letter}:\")){return}; Start-Sleep -Milliseconds 500 }; throw "Drive ${Letter}: is not open for writing" }
 function Invoke-Step{ & $py @args; if($LASTEXITCODE){throw "Failed: $args"} }
 Wait-Drive
 if(!$KeepInstalled){
  Remove-Item "$out\package" -Recurse -Force -ErrorAction SilentlyContinue
  Expand-Archive (Get-ChildItem "$root\dist\HFSBridge-*.zip"|Sort-Object LastWriteTime|Select-Object -Last 1).FullName "$out\package"
  & "$out\package\HFSBridge\hfsbridge.exe" install; if($LASTEXITCODE){throw 'Installation failed'}
  if((Get-FileHash $x).Hash -ne (Get-FileHash "$out\package\HFSBridge\hfsbridge.exe").Hash){throw 'Another version is installed'}
  Wait-Drive
 }
 if(Test-Path $state){Remove-Item $state}
 Invoke-Step "$PSScriptRoot\physical.py" HFSBridge $Letter $state load $Scale
 Invoke-Step "$PSScriptRoot\physical.py" HFSBridge $Letter $state verify
 $service=(Get-CimInstance Win32_Service -Filter "Name='HFSBridge'").ProcessId
 Invoke-Step "$PSScriptRoot\interrupt.py" HFSBridge $service $Letter $state "$env:ProgramFiles\HFSBridge\data" $Rounds
 Invoke-Step "$PSScriptRoot\physical.py" HFSBridge $Letter $state expected "$out\release.expected"
 & $x ask HFSBridge eject $Letter; if($LASTEXITCODE){throw 'Eject failed'}
 'RELEASE CHECK PASSED. Now check the drive on a Mac: tests/mac/physical.sh release.expected'
}catch{ "RELEASE CHECK FAILED: $_" }finally{ Stop-Transcript|Out-Null }
