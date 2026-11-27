# A torture-fájlok megnyitása a valódi appban, mérőmódban, képernyőképpel.
# Előtte: cargo run --release -p jv-core --example gen_torture -- testdata/torture
param([string]$Exe = "target/release/jsonviewer.exe", [string[]]$Only = @())
$dir = Join-Path $PSScriptRoot "torture"
$cases = Get-Content (Join-Path $dir "cases.tsv") | ForEach-Object { $c = $_ -split "`t"; @{ name = $c[0]; file = $c[1]; needle = $c[2] } }
$cases += @{ name = "app_exe"; file = "app_exe.bin"; needle = "" }
foreach ($c in $cases) {
    if ($Only.Count -gt 0 -and $Only -notcontains $c.name) { continue }
    $res = Join-Path $dir "m_$($c.name).json"
    $shot = Join-Path $dir "shot_$($c.name).png"
    Remove-Item $res, $shot -ErrorAction SilentlyContinue
    # A Start-Process nem idéz: szóközös argumentumokat magunknak kell idézőjelbe tenni.
    $q = { param($s) '"' + $s + '"' }
    $args = @((& $q (Join-Path $dir $c.file)), "--measure", (& $q $res), "--screenshot", (& $q $shot))
    if ($c.needle) { $args += @("--search", (& $q $c.needle)) }
    $t = [Diagnostics.Stopwatch]::StartNew()
    $p = Start-Process -FilePath $Exe -ArgumentList $args -PassThru
    $ok = $p.WaitForExit(120000)
    if (-not $ok) { $p.Kill(); Write-Output "$($c.name): IDŐTÚLLÉPÉS (120 s) — lefagyott?" ; continue }
    $j = Get-Content $res -Raw -ErrorAction SilentlyContinue | ConvertFrom-Json
    Write-Output ("{0,-15} exit {1}, {2,6:N0} ms össz | első sorok {3} ms | index {4} ms | sorok {5} | görgetés p95 {6} ms | ugrás {7} ms → {8} | WS csúcs {9} MiB {10}" -f `
        $c.name, $p.ExitCode, $t.ElapsedMilliseconds, $j.open_to_first_rows_ms, $j.index_total_ms, $j.scroll_test_row_count, $j.scroll_frame_cpu_p95_ms, $j.jump_to_hit_ms, $j.jumped_to_path, $j.ws_peak_mib, ($j.error + $j.timeout_in_phase + $j.jump_message + $j.first_rows))
}
