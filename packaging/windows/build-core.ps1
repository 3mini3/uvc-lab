param([switch]$Offline,
      [string]$BuildTargetDir)
$ErrorActionPreference='Stop'
Set-Location "$PSScriptRoot\..\.."
if (!$BuildTargetDir) { $BuildTargetDir = "$PWD\target\setup-stage\target" }
$previousFlags=$env:RUSTFLAGS
try {
  $env:RUSTFLAGS='-C target-feature=+crt-static'
  $cargoArgs=@('build','--release','--locked','--bin','uvc-lab','--target-dir',$BuildTargetDir)
  if($Offline){$cargoArgs+='--offline'}
  & cargo @cargoArgs
  if ($LASTEXITCODE -ne 0) { throw 'Cargo build failed' }
} finally {
  $env:RUSTFLAGS=$previousFlags
}
