# Attaches ProcDump to every fl-dart that starts, so that one that crashes
# leaves a dump in $Dumps, until the file $Stop is there. For the Windows
# Arm64 lane, whose rare crash is told from a new one only by its stack:
# Windows' own LocalDumps writes nothing on that image.
#
# It fails no lane: without ProcDump the tests run as they would have, and
# the lane says so. An fl-dart that ends before it is seen, within about a
# quarter of a second, is missed.
param(
    [Parameter(Mandatory)][string]$Dumps,
    [Parameter(Mandatory)][string]$Stop
)
$ErrorActionPreference = 'Stop'
try {
    New-Item -ItemType Directory -Force $Dumps | Out-Null
    $zip = Join-Path $env:RUNNER_TEMP 'procdump.zip'
    $dir = Join-Path $env:RUNNER_TEMP 'procdump'
    Invoke-WebRequest https://download.sysinternals.com/files/Procdump.zip -OutFile $zip -TimeoutSec 60
    Expand-Archive -Force $zip $dir
    $procdump = Join-Path $dir 'procdump64a.exe'
    # The download has no fixed version to pin: it is held to its signer.
    $signed = Get-AuthenticodeSignature $procdump
    if ($signed.Status -ne 'Valid' -or $signed.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
        throw "ProcDump is not signed by Microsoft: $($signed.Status)"
    }
} catch {
    Write-Host "::warning::a crash will leave no dump: $_"
    exit 0
}
$watching = @{}
$seen = 0
while (-not (Test-Path $Stop)) {
    foreach ($p in Get-Process -Name fl-dart -ErrorAction SilentlyContinue) {
        if ($watching.ContainsKey($p.Id)) { continue }
        # -mm: stacks and registers, not the whole memory. -e: only for an
        # exception nothing handles.
        $watching[$p.Id] = Start-Process $procdump -PassThru -WindowStyle Hidden `
            -ArgumentList '-accepteula', '-mm', '-e', $p.Id, "`"$Dumps`""
        $seen++
    }
    # A process's number is used again once it has ended, and its ProcDump
    # ends with it.
    foreach ($id in @($watching.Keys)) {
        if ($watching[$id].HasExited) { $watching.Remove($id) }
    }
    Start-Sleep -Milliseconds 200
}
foreach ($w in $watching.Values) {
    if (-not $w.WaitForExit(30000)) { $w.Kill() }
}
Write-Host "watched $seen runs of fl-dart for a crash: $(@(Get-ChildItem $Dumps -Filter *.dmp).Count) dumps"
exit 0
