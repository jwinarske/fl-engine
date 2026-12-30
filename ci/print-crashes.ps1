# Prints the stack of each crash catch-crashes.ps1 left in $Dumps, the
# newest four. Only the log has them: the repository is public, and a dump
# holds pieces of the memory of a process that was given the job's token.
param([Parameter(Mandatory)][string]$Dumps)
$cdb = 'C:\Program Files (x86)\Windows Kits\10\Debuggers\arm64\cdb.exe'
$kept = @(Get-ChildItem $Dumps -Filter *.dmp -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending)
"$($kept.Count) dumps"
if ($kept.Count -and -not (Test-Path $cdb)) {
    Write-Host "::warning::a crash left a dump, and there is no debugger here to read it"
    exit 0
}
$here = (Resolve-Path target/debug).Path
$symbols = "$here;srv*$env:RUNNER_TEMP\symbols*https://msdl.microsoft.com/download/symbols"
$kept | Select-Object -First 4 | ForEach-Object {
    "===== $($_.Name)"
    & $cdb -z $_.FullName -y $symbols -i "$here;$symbols" -c '.exr -1; .ecxr; r; kn 60; ~*kn 30; lm; q'
}
exit 0
