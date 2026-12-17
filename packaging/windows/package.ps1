param([string]$NSIS,
      [string]$SevenZip,
      [string]$Core)
$ErrorActionPreference='Stop'
Set-Location "$PSScriptRoot\..\.."
if (!$Core) { $Core = "$PWD\target\setup-stage\target\release\uvc-lab.exe" }
if (!$NSIS) {
  $NSIS = @((Get-Command makensis.exe -ErrorAction SilentlyContinue).Source,
             "$env:ProgramFiles\NSIS\makensis.exe",
             "${env:ProgramFiles(x86)}\NSIS\makensis.exe",
             "$env:LOCALAPPDATA\tauri\NSIS\makensis.exe") | Where-Object {$_ -and (Test-Path -LiteralPath $_)} | Select-Object -First 1
}
if (!$SevenZip) {
  $SevenZip = @((Get-Command 7z.exe -ErrorAction SilentlyContinue).Source,
                "$env:ProgramFiles\7-Zip\7z.exe") | Where-Object {$_ -and (Test-Path -LiteralPath $_)} | Select-Object -First 1
}
if (!$NSIS -or !$SevenZip) { throw 'Install NSIS and 7-Zip first' }
if (!(Test-Path -LiteralPath $Core)) { throw 'Run build-core.ps1 first' }
foreach ($name in @('LICENSE','THIRD_PARTY_NOTICES.txt')) {
  if (!(Test-Path -LiteralPath $name)) { throw "Missing distribution notice $name" }
}
$core = (Resolve-Path -LiteralPath $Core).Path
New-Item -ItemType Directory -Force target | Out-Null
& $NSIS /V2 "/DCORE_EXE=$core" "$PSScriptRoot\setup.nsi"
if ($LASTEXITCODE -ne 0) { throw 'NSIS build failed' }
$file = "$PWD\target\UVC-Lab-setup.exe"
$dir = "$PWD\target\setup-test-$([guid]::NewGuid().ToString('N'))"
& $SevenZip x $file "-o$dir" -bso0
if ($LASTEXITCODE -ne 0) { throw 'Archive check failed' }
foreach ($pair in @(@('uvc-lab.exe',$core),@('Check-AI.ps1',"$PSScriptRoot\Check-AI.ps1"),@('UVC-Lab-Guide.txt',"$PSScriptRoot\UVC-Lab-Guide.txt"),@('LICENSE.txt',"$PWD\LICENSE"),@('THIRD_PARTY_NOTICES.txt',"$PWD\THIRD_PARTY_NOTICES.txt"))) {
  if ((Get-FileHash -LiteralPath "$dir\$($pair[0])").Hash -ne (Get-FileHash -LiteralPath $pair[1]).Hash) { throw "Payload mismatch $($pair[0])" }
}
$hash = (Get-FileHash -LiteralPath $file).Hash.ToLowerInvariant()
"$hash  UVC-Lab-setup.exe" | Set-Content -Encoding Ascii "$file.sha256"
Write-Host "$dir $hash"
