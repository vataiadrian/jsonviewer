# Runs measure mode on several files; the JSON results and screenshots go into testdata/.
param([string]$Exe = "target/release/jsonviewer.exe")
$out = Join-Path $PSScriptRoot "."
$runs = @(
    @{ name = "tiny";     file = "tiny.json";      search = "világ" },
    @{ name = "json1g";   file = "users_1g.json";  search = "u2536947@" },
    @{ name = "ndjson1g"; file = "log_1g.jsonl";   search = "u2530000@" },
    @{ name = "json5g";   file = "users_5g.json";  search = "Szeged" }
)
function Read-Warm([string]$Path) {
    # Equal conditions: the file must be in the OS page cache (otherwise on an HDD we'd measure the disk).
    $fs = [System.IO.File]::OpenRead($Path)
    try {
        $buf = New-Object byte[] (16MB)
        while ($fs.Read($buf, 0, $buf.Length) -gt 0) { }
    } finally { $fs.Dispose() }
}

foreach ($r in $runs) {
    Read-Warm (Join-Path $out $r.file)
    $res = Join-Path $out "m_$($r.name).json"
    $shot = Join-Path $out "shot_$($r.name).png"
    Remove-Item $res, $shot -ErrorAction SilentlyContinue
    $p = Start-Process -FilePath $Exe -ArgumentList @((Join-Path $out $r.file), "--measure", $res, "--search", $r.search, "--screenshot", $shot) -PassThru
    if (-not $p.WaitForExit(900000)) { $p.Kill(); Write-Output "$($r.name): TIMEOUT" }
    Write-Output "=== $($r.name) (exit $($p.ExitCode))"
    Get-Content $res -ErrorAction SilentlyContinue
}
