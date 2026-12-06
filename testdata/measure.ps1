# Runs measure mode on several files; the JSON results and screenshots go into testdata/.
# A run with `mutate` also measures a whole-file jq mutation (run, preview, apply, undo).
param([string]$Exe = "target/release/jsonviewer.exe", [string[]]$Only = @())
$out = Join-Path $PSScriptRoot "."
$runs = @(
    @{ name = "tiny";     file = "tiny.json";      search = "világ" },
    @{ name = "json1g";   file = "users_1g.json";  search = "u2536947@";
       mutate = '(.users[] | select(.id == 2530000)).score |= 999' },
    @{ name = "json1g_bulk"; file = "users_1g.json";
       mutate = '(.users[] | select(.id % 1000 == 0)).score |= 0' },
    @{ name = "json1g_lazy"; file = "users_1g.json";
       mutate = 'del(.users[5]) | .meta.version = 2' },
    @{ name = "ndjson1g"; file = "log_1g.jsonl";   search = "u2530000@";
       mutate = '(select(.user == "u2530000@pelda.hu")).level = "audit"' },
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
# One command-line argument, quoted for the Windows C runtime (a filter has spaces and quotes).
function Format-Arg([string]$s) {
    '"' + ($s -replace '(\\*)"', '$1$1\"') + '"'
}

foreach ($r in $runs) {
    if ($Only.Count -gt 0 -and $Only -notcontains $r.name) { continue }
    Read-Warm (Join-Path $out $r.file)
    $res = Join-Path $out "m_$($r.name).json"
    $shot = Join-Path $out "shot_$($r.name).png"
    Remove-Item $res, $shot -ErrorAction SilentlyContinue
    $argv = @((Format-Arg (Join-Path $out $r.file)), "--measure", (Format-Arg $res), "--screenshot", (Format-Arg $shot))
    if ($r.search) { $argv += @("--search", (Format-Arg $r.search)) }
    if ($r.mutate) { $argv += @("--mutate", (Format-Arg $r.mutate)) }
    $p = Start-Process -FilePath $Exe -ArgumentList ($argv -join " ") -PassThru
    if (-not $p.WaitForExit(900000)) { $p.Kill(); Write-Output "$($r.name): TIMEOUT" }
    Write-Output "=== $($r.name) (exit $($p.ExitCode))"
    Get-Content $res -ErrorAction SilentlyContinue
}
